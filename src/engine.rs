//! The gameplay simulation engine: replays a replay against a processed
//! The gameplay simulation engine: replays a replay against a processed

use crate::mods::Mods;
use crate::process::{NestedKind, ProcKind, ProcObject, ProcessedBeatmap, TAIL_LENIENCY};
use crate::replay::ReplayFrame;
use crate::score::{hit_result_ext, HitResult, Judgement, ScoreProcessor};
use crate::vec2::Vec2;
use std::collections::VecDeque;

pub const MISS_WINDOW: f64 = 400.0;
const SIXTY_FRAME_TIME: f64 = 1000.0 / 60.0;
const ALLOWED_IMPORTANT_TIME_SPAN: f64 = SIXTY_FRAME_TIME * 1.2;
const SLIDER_SUBSTEP_MS: f64 = 1.0;
const FOLLOW_AREA: f32 = 2.4;
const OBJECT_RADIUS_CENTER: (f32, f32) = (256.0, 192.0);
const RELAX_LENIENCY: f64 = 12.0;
const LEGACY_WEB_API_PLACEHOLDER_VERSION: i32 = 20151228;
const STABLE_VER_2015_ERA_END: i32 = 20160101;
const STABLE_VER_POST_HANDLING: i32 = 20190506;
const STABLE_VER_SPINNER_OVERHAUL: i32 = 20190510;
const DOTNET_TICKS_PER_DAY: u64 = 864_000_000_000;

/// Converts `.NET DateTime.Ticks` (100ns intervals since `0001-01-01T00:00:00Z`)
/// to a compact `YYYYMMDD` integer using Howard Hinnant's civil-from-days formula.
fn dotnet_ticks_to_yyyymmdd(ticks: u64) -> i32 {
    let z = (ticks / DOTNET_TICKS_PER_DAY) as i64 + 306;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    (y * 10_000 + m as i64 * 100 + d as i64) as i32
}

/// Resolves an osu!stable `.osr` header `(version, timestamp_ticks)` into a single
/// monotonic `YYYYMMDD` version. When osu!'s web API returns placeholder `20151228`
/// (or version is missing) with a valid timestamp, falls back to the UTC replay date.
fn resolve_effective_legacy_version(version: i32, timestamp_ticks: u64) -> i32 {
    if (version <= 0 || version == LEGACY_WEB_API_PLACEHOLDER_VERSION) && timestamp_ticks > 0 {
        dotnet_ticks_to_yyyymmdd(timestamp_ticks)
    } else if version > 0 {
        version
    } else {
        0
    }
}

#[derive(Clone, Copy)]
pub struct HitWindows {
    pub great: f64,
    pub ok: f64,
    pub meh: f64,
}

impl HitWindows {
    /// `OsuHitWindows.SetDifficulty` (floor - 0.5; miss window fixed at 400).
    pub fn from_od(od: f64) -> HitWindows {
        HitWindows {
            great: crate::beatmap::difficulty_range(od, 80.0, 50.0, 20.0).floor() - 0.5,
            ok: crate::beatmap::difficulty_range(od, 140.0, 100.0, 60.0).floor() - 0.5,
            meh: crate::beatmap::difficulty_range(od, 200.0, 150.0, 100.0).floor() - 0.5,
        }
    }

    pub fn window_for(&self, result: HitResult) -> f64 {
        match result {
            HitResult::Great => self.great,
            HitResult::Ok => self.ok,
            HitResult::Meh => self.meh,
            HitResult::Miss => MISS_WINDOW,
            _ => 0.0,
        }
    }

    /// `HitWindows.ResultFor` for osu (Great/Ok/Meh allowed, plus the fixed
    /// 400ms Miss window: presses beyond the meh window but within 400ms
    /// judge as Miss rather than being ignored).
    pub fn result_for(&self, time_offset: f64) -> HitResult {
        let time_offset = time_offset.abs();
        if time_offset <= self.great {
            HitResult::Great
        } else if time_offset <= self.ok {
            HitResult::Ok
        } else if time_offset <= self.meh {
            HitResult::Meh
        } else if time_offset <= MISS_WINDOW {
            HitResult::Miss
        } else {
            HitResult::None
        }
    }

    /// `HitWindows.CanBeHit` (against the Meh window).
    pub fn can_be_hit(&self, time_offset: f64) -> bool {
        time_offset <= self.meh
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Left,
    Right,
}

/// Input-blocking conversion mod (`OsuModAlternate` / `OsuModSingleTap`,
/// `InputBlockingMod.cs`). Lazer-only; incompatible with Classic/Relax/Autoplay.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum InputBlockMode {
    #[default]
    None,
    Alternate,
    SingleTap,
}

/// One visual "note lock" shake, produced when a press is rejected with
/// `ClickAction::Shake` (`DrawableHitCircle.CheckForResult` /
/// `DrawableExtensions.Shake`). The renderer replays the 120ms
/// `ShakeContainer` motion from this start time.
#[derive(Clone, Copy, Debug)]
pub struct ShakeEvent {
    /// Press time (gameplay clock ms).
    pub time: f64,
    pub object_index: usize,
    /// The receptor was a slider head (`DrawableSliderHead.Shake`, which also
    /// shakes the parent slider body).
    pub is_head: bool,
}

#[derive(Clone, Debug)]
pub struct TimelineEntry {
    pub time: f64,
    pub object_index: usize,
    pub label: String,
    pub result: HitResult,
    pub combo: i32,
    pub score: i64,
    pub classic_score: i64,
    pub accuracy: f64,
    pub unstable_rate: Option<f64>,
    pub time_offset: f64,
    /// Engine cursor at the instant this entry was produced. For
    /// press-dispatched hits this is the consumed replay frame's exact
    /// recorded position (lazer `CursorPositionAtHit`); for
    /// time-triggered judgements it is the same interpolated cursor the
    /// judgement itself saw. Position consumers (results `AccuracyHeatmap`,
    /// `AimErrorMeter`) must use this, not a re-interpolation off the
    /// visual snapshots.
    pub cursor: Vec2,
}

/// Visual state snapshot of one spinner, recorded per game frame.
#[derive(Clone, Copy, Debug)]
pub struct SpinnerSnap {
    pub object_index: usize,
    /// Raw accumulated visual rotation in degrees (`currentRotation`, can be
    /// negative).
    pub visual_rotation: f32,
    /// `SpinnerRotationTracker.Rotation`: the displayed angle, damped toward
    /// `visual_rotation` with base 0.99 per elapsed millisecond.
    pub display_rotation: f32,
    /// Score-side rotation (`SpinnerSpinHistory.TotalRotation`), degrees.
    pub total_rotation: f32,
    /// `SpinnerSpmCalculator.Result` at this frame (spins per minute).
    pub spm: f32,
    pub tracking: bool,
}

/// Visual state snapshot of one game frame (60fps frame-stable playback).
/// Recorded after the stability iterations settle for the frame.
#[derive(Clone, Debug)]
pub struct FrameSnap {
    /// Reference clock time at the end of this game frame.
    pub time: f64,
    /// Interpolated cursor position at `time`.
    pub cursor: Vec2,
    pub left: bool,
    pub right: bool,
    /// Smoke button state (key overlay only; no gameplay effect).
    pub smoke: bool,
    /// Slider tracking states for objects in their visual lifespan.
    pub sliders: Vec<(usize, bool)>,
    pub spinners: Vec<SpinnerSnap>,
}

#[derive(Default)]
struct SliderRuntime {
    tracking: bool,
    /// Exact sub-step `DrawableSlider.Tracking` transition timeline `(time, tracking)`
    /// recorded while `!DrawableSlider.Judged` (drives `FollowCircle` press/release).
    tracking_events: Vec<(f64, bool)>,
    time_to_accept_any_key_after: Option<f64>,
    last_pressed_mask: u8,
    head_hit_action: Option<Action>,
    /// `DrawableSliderHead.LifetimeEnd` after judgement (`Expire()`).
    head_lifetime_end: Option<f64>,
    /// True once `headContainer.UpdateChildrenLife()` marks the head dead.
    head_expired: bool,
    /// Stable replay tracking button mask (`0=None, 1=Left, 2=Right, 3=Left|Right`).
    stable_down_button: u8,
    /// Timestamp when stable slider tracking last started.
    slide_start: Option<f64>,
    /// osu!stable (`danser-go`) polyline-derived slider EndTime (floored ms).
    stable_end_time: f64,
    /// osu!stable `StartTime + floor(float32(scoringLengthTotal) / velocity)`,
    /// used for the `-36ms` tail check (may differ by 1ms from `stable_end_time`).
    stable_tail_end_time: f64,
    /// osu!stable (`danser-go`) polyline-derived repeat timestamps (floored ms).
    stable_repeat_times: Vec<f64>,
    /// osu!stable (`danser-go`) `scorePath` segments in unreflected coordinates.
    stable_score_path: Vec<crate::stable_slider::StablePathLine>,
    /// Modern and 2015 osu!stable exact slider tick timestamps (truncated/floored ms).
    stable_tick_times: Vec<f64>,
    /// Base timing judgement (`Great`/`Ok`/`Meh`) of the slider head click,
    /// used to cap slider body accuracy under osu!stable `ScoreV2`.
    stable_head_base_result: Option<HitResult>,
}

#[derive(Default)]
struct StableKeyState {
    prev_left: bool,
    prev_right: bool,
    left_cond: bool,
    right_cond: bool,
    game_down_state: bool,
    mouse_down_button: u8,
    last_button: u8,
    last_button2: u8,
}

#[derive(Default)]
struct RelaxRuntime {
    is_down_state: bool,
    was_left: bool,
    last_process_time: f64,
    last_state_change_time: f64,
}

struct SpinnerRuntime {
    judged: bool,
    result: Option<HitResult>,
    last_angle: Option<f32>,
    tracking: bool,
    completed_spins: i32,
    total_accumulated_rotation: f32,
    /// `SpinnerRotationTracker.Rotation`: display angle, damped toward
    /// `total_accumulated_rotation`.
    display_rotation: f32,
    /// Time of the previous `RotationTracker.Update` (for the damp exponent).
    last_rotation_update: f64,
    /// `SpinnerSpmCalculator` record queue (time, `TotalRotation`), 595ms.
    spm_records: VecDeque<(f64, f32)>,
    /// `SpinnerSpmCalculator.Result`.
    spm: f32,
    total_accumulated_rotation_at_last_completion: f32,
    current_spin_max_rotation: f32,
    last_report_time: f64,
    completed_full_spins: i32,
    next_tick: usize,
    // osu!stable (`danser-go` `Spinner.processStable`) fields
    stable_requirement: i64,
    stable_max_accel: f64,
    stable_last_angle: f64,
    stable_updated_before: bool,
    stable_frame_variance: f64,
    stable_theoretical_vel: f64,
    stable_current_vel: f64,
    stable_zero_count: i64,
    stable_rotation_count_fd: f64,
    stable_rotation_count_f: f32,
    stable_rotation_count: i64,
    stable_last_rotation_count: i64,
    stable_scoring_rotation_count: i64,
    stable_rpm: f64,
    stable_visual_total_rotation: Option<f32>,
}

impl SpinnerRuntime {
    fn new(start_time: f64, end_time: f64, od: f64) -> SpinnerRuntime {
        let spinner_time = end_time.trunc() as i64 - start_time.trunc() as i64;
        let spinner_ratio = crate::health::difficulty_range(od, 3.0, 5.0, 7.5);
        let stable_requirement = (spinner_time as f64 / 1000.0 * spinner_ratio) as i64;
        let stable_max_accel = 0.00008 + ((5000.0 - spinner_time as f64) / 1000.0 / 2000.0).max(0.0);
        SpinnerRuntime {
            judged: false,
            result: None,
            last_angle: None,
            tracking: false,
            completed_spins: 0,
            total_accumulated_rotation: 0.0,
            display_rotation: 0.0,
            last_rotation_update: f64::NEG_INFINITY,
            spm_records: VecDeque::new(),
            spm: 0.0,
            total_accumulated_rotation_at_last_completion: 0.0,
            current_spin_max_rotation: 0.0,
            last_report_time: f64::NEG_INFINITY,
            completed_full_spins: 0,
            next_tick: 0,
            stable_requirement,
            stable_max_accel,
            stable_last_angle: 0.0,
            stable_updated_before: false,
            stable_frame_variance: SIXTY_FRAME_TIME,
            stable_theoretical_vel: 0.0,
            stable_current_vel: 0.0,
            stable_zero_count: 0,
            stable_rotation_count_fd: 0.0,
            stable_rotation_count_f: 0.0,
            stable_rotation_count: 0,
            stable_last_rotation_count: 0,
            stable_scoring_rotation_count: 0,
            stable_rpm: 0.0,
            stable_visual_total_rotation: None,
        }
    }

    fn current_spin_rotation(&self) -> f32 {
        self.total_accumulated_rotation - self.total_accumulated_rotation_at_last_completion
    }

    fn total_rotation(&self) -> f32 {
        if let Some(v) = self.stable_visual_total_rotation {
            return v;
        }
        360.0 * self.completed_spins as f32 + self.current_spin_max_rotation
    }

    fn report_delta(&mut self, current_time: f64, delta: f32) {
        if delta == 0.0 {
            return;
        }

        self.total_accumulated_rotation += delta;

        if current_time >= self.last_report_time {
            let csr = self.current_spin_rotation();
            self.current_spin_max_rotation = self.current_spin_max_rotation.max(csr.abs());

            while self.current_spin_max_rotation >= 360.0 {
                let direction = csr.signum();

                self.completed_spins += 1;
                self.total_accumulated_rotation_at_last_completion += direction * 360.0;
                self.current_spin_max_rotation = self.current_spin_rotation().abs();
            }
        }

        self.last_report_time = current_time;
    }
}

struct ObjectRuntime {
    /// Circle: judged/result. Slider: body judged/result. Spinner: final.
    judged: bool,
    result: Option<HitResult>,
    /// Per-nested judging state for sliders (aligned with nested order).
    nested_judged: Vec<bool>,
    nested_results: Vec<Option<HitResult>>,
    /// Drawable container order: ticks (time order), repeats (time order), tail, head.
    container_order: Vec<usize>,
    slider: SliderRuntime,
    spinner: Option<SpinnerRuntime>,
}

pub struct Engine {
    objects: Vec<ProcObject>,
    windows: HitWindows,
    od: f64,
    classic_note_lock: bool,
    classic_slider_behaviour: bool,
    classic_health: bool,
    spun_out: bool,
    relax: bool,
    relax_perfect_timing: bool,
    is_legacy_replay: bool,
    half_time: bool,
    no_fail: bool,
    easy: bool,
    sudden_death: bool,
    perfect: bool,
    score_v2: bool,
    beatmap_version: i32,
    legacy_replay_version: i32,
    legacy_replay_timestamp: u64,
    effective_legacy_version: i32,
    old_stable_2015: bool,
    old_spinner_scoring: bool,
    old_post_handling: bool,
    base_hp: f32,
    base_od: f32,
    base_cs: f32,
    hard_rock: bool,
    stable_radius: f32,
    mod_mult_v1: f64,
    stable_od: f64,
    stable_preempt: i64,
    stable_hit300: i64,
    stable_hit100: i64,
    stable_hit50: i64,
    autopilot: bool,
    autoplay: bool,
    rate: f64,
    /// Beatmap HP drain rate (`Difficulty.HPDrainRate`, modded) - drives
    /// the miss-amount table and the drain-rate solver target.
    hp_drain: f64,
    /// Beatmap `Difficulty.SliderMultiplier` and `SliderTickRate` (used for
    /// osu!stable pre-v8 slider `tick_distance`).
    slider_multiplier: f64,
    slider_tick_rate: f64,
    /// `[Events]` break periods (`DrainingHealthProcessor` no-drain input).
    breaks: Vec<(f64, f64)>,
    /// Kiai sections as `(start_ms, end_ms)` intervals from beatmap timing points.
    kiai_ranges: Vec<(f64, f64)>,
    /// Effective `NewCombo` per object (`OsuBeatmapProcessor.PreProcess`:
    /// non-spinner objects that declare `new_combo`, are first, or follow a spinner).
    effective_new_combo: Vec<bool>,
    /// `IHasComboInformation.LastInCombo` per object: the NEXT non-spinner
    /// object starts a new combo (`UpdateComboInformation` marks the previous
    /// one). The final object never gets it (nothing follows).
    last_in_combo: Vec<bool>,
    pub score: ScoreProcessor,

    runtime: Vec<ObjectRuntime>,

    cursor: Vec2,
    pressed: Vec<Action>,
    prev_tick_time: Option<f64>,
    stable_last_frame_time: Option<f64>,
    stable_keys: StableKeyState,
    relax_state: RelaxRuntime,
    autopilot_frames: Vec<ReplayFrame>,
    autopilot_frame: isize,

    spawn_order: Vec<usize>,
    next_spawn: usize,
    active_objects: Vec<usize>,
    active_sliders: Vec<usize>,
    input_order: Vec<usize>,

    pub timeline: Vec<TimelineEntry>,
    /// Rejected presses that shake a hit object (`ClickAction.Shake`).
    pub shakes: Vec<ShakeEvent>,
    /// Every button press as `(time, cursor)` — the consumed replay
    /// frame's exact recorded position at the rising edge (lazer
    /// `HitReceptor` press events; smoke excluded). Feeds the
    /// `ClosestPressPosition` semantics of the results heatmap.
    pub presses: Vec<(f64, Vec2)>,
    /// Per-game-frame visual snapshots (filled by `run`).
    pub snapshots: Vec<FrameSnap>,
    /// Health processor output (filled at the end of `run`).
    pub health: crate::health::HealthInfo,
    input_block_mode: InputBlockMode,
    non_gameplay_periods: Vec<(f64, f64)>,
    last_accepted_action: Option<Action>,
    /// Blocked rising edges under `AL` (`OsuModAlternate`) / `SG`
    /// (`OsuModSingleTap`), in time order. `InputBlockingMod` triggers
    /// `ruleset.Cursor.FlashColour(Colour4.Red, 1000, Easing.OutQuint)` and
    /// blocks `HitReceptor`, `OsuCursorContainer`, and `CursorRippleVisualiser`.
    pub blocked_presses: Vec<(f64, Action)>,
}

fn stable_modded_difficulty(base: f32, easy: bool, hard_rock: bool, hr_mult: f64) -> f64 {
    let mut d = base as f64;
    if easy {
        d = (d / 2.0).max(0.0);
    }
    if hard_rock {
        d = (d * hr_mult).min(10.0);
    }
    d
}

fn compute_stable_slider_runtime(
    obj: &ProcObject,
    beatmap_version: i32,
    slider_multiplier: f64,
    slider_tick_rate: f64,
    hard_rock: bool,
    old_stable_2015: bool,
) -> Option<crate::stable_slider::StableSliderTiming> {
    let ProcKind::Slider { path, velocity, tick_distance, span_count, .. } = &obj.kind else {
        return None;
    };
    let td = effective_stable_tick_distance(
        *tick_distance,
        beatmap_version,
        slider_multiplier,
        slider_tick_rate,
    );
    let timing = if old_stable_2015 {
        crate::stable_slider::compute_stable_slider_timing_2015(
            obj.start_time,
            obj.position,
            path,
            *velocity,
            *span_count,
            hard_rock,
            beatmap_version,
            td,
            obj.end_time,
        )
    } else {
        crate::stable_slider::compute_stable_slider_timing(
            obj.start_time,
            obj.position,
            path,
            *velocity,
            td,
            *span_count,
            hard_rock,
            obj.end_time,
        )
    };
    Some(timing)
}

/// Slider path position at overall slider progress [0..1], mirroring the
/// direction on odd spans (`IHasPathWithRepeats.CurvePositionAt`).
fn path_position_at(obj: &ProcObject, progress: f64) -> Vec2 {
    match &obj.kind {
        ProcKind::Slider { path, span_count, .. } => {
            let sc = *span_count as f64;
            let mut p = (progress * sc) % 1.0;
            let span = (progress * sc) as i32;
            if span % 2 == 1 {
                p = 1.0 - p;
            }
            path.position_at(p)
        }
        _ => Vec2::ZERO,
    }
}

#[inline]
fn action_bit(action: Action) -> u8 {
    match action {
        Action::Left => 1,
        Action::Right => 2,
    }
}

/// Returns true when replay frame `idx` changes gameplay key state (`left`,
/// `right`) relative to the previous frame (`smoke` changes are excluded).
#[inline]
fn is_key_change_frame(frames: &[ReplayFrame], idx: usize) -> bool {
    let prev = if idx == 0 {
        (false, false)
    } else {
        (frames[idx - 1].left, frames[idx - 1].right)
    };
    (frames[idx].left, frames[idx].right) != prev
}

/// Interpolated cursor position at time `t` (`FramedReplayInputHandler`
/// semantics: exact at a consumed frame, linear towards the next otherwise).
fn interpolate_cursor(frames: &[ReplayFrame], next_frame: usize, t: f64) -> Vec2 {
    if frames.is_empty() {
        return Vec2::new(OBJECT_RADIUS_CENTER.0, OBJECT_RADIUS_CENTER.1);
    }
    if next_frame > 0 && frames[next_frame - 1].time == t {
        let f = &frames[next_frame - 1];
        return Vec2::new(f.position.0, f.position.1);
    }

    let start_idx = next_frame.saturating_sub(1);
    let start = &frames[start_idx];
    match frames.get(next_frame) {
        Some(end) => {
            let span = end.time - start.time;
            if span <= 0.0 {
                Vec2::new(start.position.0, start.position.1)
            } else {
                Vec2::lerp(
                    Vec2::new(start.position.0, start.position.1),
                    Vec2::new(end.position.0, end.position.1),
                    (t - start.time) / span,
                )
            }
        }
        None => Vec2::new(start.position.0, start.position.1),
    }
}

/// Builds `InputBlockingMod.nonGameplayPeriods`: the intro period up to
/// `first_object_valid_time - 1`, plus each raw `[Events]` break up to the
/// first object with `start_time >= break.end`. Only circles subtract
/// `windows.meh`; sliders and spinners return `HitWindows.Empty` (`0.0`).
fn build_non_gameplay_periods(
    objects: &[ProcObject],
    breaks: &[(f64, f64)],
    windows: HitWindows,
) -> Vec<(f64, f64)> {
    let Some(first) = objects.first() else {
        return Vec::new();
    };
    let valid_judgement_time = |obj: &ProcObject| -> f64 {
        match obj.kind {
            ProcKind::Circle => obj.start_time - windows.meh,
            ProcKind::Slider { .. } | ProcKind::Spinner { .. } => obj.start_time,
        }
    };

    let mut periods = Vec::with_capacity(1 + breaks.len());
    periods.push((f64::NEG_INFINITY, valid_judgement_time(first) - 1.0));
    for &(b_start, b_end) in breaks {
        if let Some(next_obj) = objects.iter().find(|h| h.start_time >= b_end) {
            let end = valid_judgement_time(next_obj) - 1.0;
            if end >= b_start {
                periods.push((b_start, end));
            }
        }
    }
    periods
}

impl Engine {
    pub fn new(beatmap: ProcessedBeatmap, mods: &Mods) -> Engine {
        let windows = HitWindows::from_od(beatmap.difficulty.od as f64);

        let mut runtime = Vec::with_capacity(beatmap.objects.len());
        for obj in &beatmap.objects {
            let (nested_len, container_order) = match &obj.kind {
                ProcKind::Slider { nested, .. } => {
                    let mut ticks: Vec<usize> = Vec::new();
                    let mut repeats: Vec<usize> = Vec::new();
                    let mut tail = None;
                    let mut head = None;
                    for (i, n) in nested.iter().enumerate() {
                        match n.kind {
                            NestedKind::Head => head = Some(i),
                            NestedKind::Tail => tail = Some(i),
                            NestedKind::Tick => ticks.push(i),
                            NestedKind::Repeat => repeats.push(i),
                        }
                    }
                    let mut order = Vec::new();
                    order.extend(ticks);
                    order.extend(repeats);
                    if let Some(t) = tail {
                        order.push(t);
                    }
                    if let Some(h) = head {
                        order.push(h);
                    }
                    (nested.len(), order)
                }
                _ => (0, Vec::new()),
            };

            let slider = match &obj.kind {
                ProcKind::Slider { .. } if mods.classic && mods.classic_slider_behaviour => {
                    let timing = compute_stable_slider_runtime(
                        obj,
                        beatmap.version,
                        beatmap.difficulty.slider_multiplier,
                        beatmap.difficulty.slider_tick_rate,
                        mods.hard_rock,
                        false,
                    )
                    .expect("slider timing");
                    SliderRuntime {
                        stable_end_time: timing.end_time,
                        stable_tail_end_time: timing.tail_end_time,
                        stable_repeat_times: timing.repeat_times,
                        stable_score_path: timing.score_path,
                        stable_tick_times: timing.tick_times,
                        ..SliderRuntime::default()
                    }
                }
                ProcKind::Slider { .. } => SliderRuntime {
                    stable_end_time: obj.end_time.trunc(),
                    stable_tail_end_time: obj.end_time.trunc(),
                    ..SliderRuntime::default()
                },
                _ => SliderRuntime::default(),
            };

            runtime.push(ObjectRuntime {
                judged: false,
                result: None,
                nested_judged: vec![false; nested_len],
                nested_results: vec![None; nested_len],
                container_order,
                slider,
                spinner: match &obj.kind {
                    ProcKind::Spinner { .. } => {
                        Some(SpinnerRuntime::new(obj.start_time, obj.end_time, beatmap.difficulty.od as f64))
                    }
                    _ => None,
                },
            });
        }

        let mut spawn_order: Vec<usize> = (0..beatmap.objects.len()).collect();
        spawn_order.sort_by(|&a, &b| {
            let sa = beatmap.objects[a].start_time - beatmap.objects[a].time_preempt;
            let sb = beatmap.objects[b].start_time - beatmap.objects[b].time_preempt;
            sa.total_cmp(&sb).then(a.cmp(&b))
        });

        let mut input_order: Vec<usize> = (0..beatmap.objects.len()).collect();
        input_order.sort_by(|&a, &b| {
            beatmap.objects[a]
                .start_time
                .partial_cmp(&beatmap.objects[b].start_time)
                .unwrap()
                .then(a.cmp(&b))
        });

        let mut effective_new_combo = vec![false; beatmap.objects.len()];
        let mut last_in_combo = vec![false; beatmap.objects.len()];
        for i in 0..beatmap.objects.len() {
            let is_spinner = beatmap.objects[i].is_spinner();
            let prev_is_spinner = i > 0 && beatmap.objects[i - 1].is_spinner();
            if !is_spinner && (beatmap.objects[i].new_combo || i == 0 || prev_is_spinner) {
                effective_new_combo[i] = true;
                if i > 0 {
                    last_in_combo[i - 1] = true;
                }
            }
        }

        let autopilot_frames = if mods.autopilot {
            crate::auto::generate_from_objects(&beatmap.objects, beatmap.difficulty.od as f64, mods.rate, false)
        } else {
            Vec::new()
        };

        let (base_hp, base_od, base_cs) = if mods.easy {
            (beatmap.difficulty.hp * 2.0, beatmap.difficulty.od * 2.0, beatmap.difficulty.cs * 2.0)
        } else if mods.hard_rock {
            (
                (beatmap.difficulty.hp / 1.4).min(10.0),
                (beatmap.difficulty.od / 1.4).min(10.0),
                (beatmap.difficulty.cs / 1.3).min(10.0),
            )
        } else {
            (beatmap.difficulty.hp, beatmap.difficulty.od, beatmap.difficulty.cs)
        };
        let od_f64 = beatmap.difficulty.od as f64;
        let stable_od = od_f64;
        let stable_preempt =
            crate::beatmap::difficulty_range(beatmap.difficulty.ar as f64, 1800.0, 1200.0, 450.0)
                as i64;
        let stable_hit300 = crate::beatmap::difficulty_range(stable_od, 80.0, 50.0, 20.0) as i64;
        let stable_hit100 = crate::beatmap::difficulty_range(stable_od, 140.0, 100.0, 60.0) as i64;
        let stable_hit50 = crate::beatmap::difficulty_range(stable_od, 200.0, 150.0, 100.0) as i64;
        let mod_mult_v1 = crate::score::mod_multiplier_v1(mods);
        let stable_radius = (crate::beatmap::difficulty_range(
            beatmap.difficulty.cs as f64,
            54.4,
            32.0,
            9.6,
        ) * 1.00041) as f32;

        Engine {
            objects: beatmap.objects,
            windows,
            od: od_f64,
            classic_note_lock: mods.classic_note_lock,
            classic_slider_behaviour: mods.classic_slider_behaviour,
            classic_health: mods.classic_health,
            spun_out: mods.spun_out,
            relax: mods.relax,
            relax_perfect_timing: mods.relax_perfect_timing,
            is_legacy_replay: mods.classic,
            half_time: mods.half_time,
            no_fail: mods.no_fail,
            easy: mods.easy,
            sudden_death: mods.sudden_death,
            perfect: mods.perfect,
            score_v2: mods.score_v2,
            beatmap_version: beatmap.version,
            legacy_replay_version: 0,
            legacy_replay_timestamp: 0,
            effective_legacy_version: 0,
            old_stable_2015: false,
            old_spinner_scoring: false,
            old_post_handling: false,
            base_hp,
            base_od,
            base_cs,
            hard_rock: mods.hard_rock,
            stable_radius,
            mod_mult_v1,
            stable_od,
            stable_preempt,
            stable_hit300,
            stable_hit100,
            stable_hit50,
            autopilot: mods.autopilot,
            autoplay: mods.autoplay,
            rate: mods.rate,
            hp_drain: beatmap.difficulty.hp as f64,
            slider_multiplier: beatmap.difficulty.slider_multiplier,
            slider_tick_rate: beatmap.difficulty.slider_tick_rate,
            breaks: beatmap.breaks,
            kiai_ranges: beatmap.kiai_ranges,
            effective_new_combo,
            last_in_combo,
            score: ScoreProcessor::new(mods.score_multiplier_v2()),
            runtime,
            cursor: Vec2::new(256.0, 192.0),
            pressed: Vec::new(),
            prev_tick_time: None,
            stable_last_frame_time: None,
            stable_keys: StableKeyState::default(),
            relax_state: RelaxRuntime::default(),
            autopilot_frames,
            autopilot_frame: -1,
            spawn_order,
            next_spawn: 0,
            active_objects: Vec::new(),
            active_sliders: Vec::new(),
            input_order,
            timeline: Vec::new(),
            shakes: Vec::new(),
            presses: Vec::new(),
            snapshots: Vec::new(),
            health: crate::health::HealthInfo::default(),
            input_block_mode: InputBlockMode::None,
            non_gameplay_periods: Vec::new(),
            last_accepted_action: None,
            blocked_presses: Vec::new(),
        }
    }

    pub fn objects(&self) -> &[ProcObject] {
        &self.objects
    }

    pub fn breaks(&self) -> &[(f64, f64)] {
        &self.breaks
    }

    pub fn kiai_ranges(&self) -> &[(f64, f64)] {
        &self.kiai_ranges
    }

    /// Overrides the ScoreProcessor's total score multiplier before `run()`.
    /// Used by hosts to fold lazer-only mod multipliers (e.g. `TC`, `BL`) into
    /// the single `round_to_even` pass so both `total_score` and
    /// `classic_display_score` stay exact.
    pub fn set_score_multiplier(&mut self, multiplier: f64) {
        self.score.score_multiplier = multiplier;
    }

    /// Configures `OsuModAlternate` (`AL`) / `OsuModSingleTap` (`SG`) input
    /// blocking (`InputBlockingMod.cs`) before `run()`. Ignored for classic,
    /// relax, and autoplay runs.
    pub fn set_input_block_mode(&mut self, mode: InputBlockMode) {
        self.input_block_mode = mode;
        if mode != InputBlockMode::None {
            self.non_gameplay_periods =
                build_non_gameplay_periods(&self.objects, &self.breaks, self.windows);
        } else {
            self.non_gameplay_periods.clear();
        }
    }

    #[inline]
    fn input_blocking_active(&self) -> bool {
        self.input_block_mode != InputBlockMode::None
            && !self.is_legacy_replay
            && !self.relax
            && !self.autoplay
    }

    #[inline]
    fn in_non_gameplay_period(&self, t: f64) -> bool {
        self.non_gameplay_periods
            .iter()
            .any(|&(s, e)| t >= s && t <= e)
    }

    fn check_input_block(&mut self, t: f64, action: Action) -> bool {
        if self.in_non_gameplay_period(t) {
            return true;
        }
        let valid = match self.input_block_mode {
            InputBlockMode::Alternate => self.last_accepted_action != Some(action),
            InputBlockMode::SingleTap => {
                self.last_accepted_action.is_none() || self.last_accepted_action == Some(action)
            }
            InputBlockMode::None => true,
        };
        if valid {
            self.last_accepted_action = Some(action);
            true
        } else {
            self.blocked_presses.push((t, action));
            false
        }
    }

    /// Sets both the `.osr` header client version and `.NET DateTime.Ticks` timestamp
    /// in a single call, refreshing legacy era flags once.
    pub fn set_legacy_replay_info(&mut self, version: i32, timestamp_ticks: u64) {
        self.legacy_replay_version = version;
        self.legacy_replay_timestamp = timestamp_ticks;
        self.refresh_legacy_replay_flags();
    }

    /// Returns the resolved monotonic `YYYYMMDD` legacy version used for era selection
    /// (`0` for non-legacy lazer replays or when no version/timestamp is available).
    pub fn effective_legacy_version(&self) -> i32 {
        self.effective_legacy_version
    }

    /// Sets the osu! client version from the `.osr` header.
    /// Only applies when `is_legacy_replay` is true (stays isolated from Lazer `OsuModClassic`).
    pub fn set_legacy_replay_version(&mut self, version: i32) {
        self.legacy_replay_version = version;
        self.refresh_legacy_replay_flags();
    }

    /// Sets the `.osr` header timestamp (`.NET DateTime.Ticks`, 100ns since `0001-01-01` UTC).
    /// Resolves web-API `20151228` placeholder replays into their real `YYYYMMDD` era.
    pub fn set_legacy_replay_timestamp(&mut self, timestamp_ticks: u64) {
        self.legacy_replay_timestamp = timestamp_ticks;
        self.refresh_legacy_replay_flags();
    }

    fn refresh_legacy_replay_flags(&mut self) {
        let prev_2015 = self.old_stable_2015;
        let prev_old_spin = self.old_spinner_scoring;

        let eff = if self.is_legacy_replay {
            resolve_effective_legacy_version(self.legacy_replay_version, self.legacy_replay_timestamp)
        } else {
            0
        };
        self.effective_legacy_version = eff;
        self.old_stable_2015 = eff > 0 && eff < STABLE_VER_2015_ERA_END;
        self.old_spinner_scoring = eff > 0 && eff < STABLE_VER_SPINNER_OVERHAUL;
        self.old_post_handling =
            eff >= STABLE_VER_2015_ERA_END && eff < STABLE_VER_POST_HANDLING;

        if self.old_stable_2015 != prev_2015 && self.classic_slider_behaviour {
            self.rebuild_stable_slider_timings();
        }

        if self.old_spinner_scoring != prev_old_spin {
            self.refresh_stable_spinner_requirements();
        }
    }

    fn rebuild_stable_slider_timings(&mut self) {
        for (i, obj) in self.objects.iter().enumerate() {
            if let Some(timing) = compute_stable_slider_runtime(
                obj,
                self.beatmap_version,
                self.slider_multiplier,
                self.slider_tick_rate,
                self.hard_rock,
                self.old_stable_2015,
            ) {
                let sr = &mut self.runtime[i].slider;
                sr.stable_end_time = timing.end_time;
                sr.stable_tail_end_time = timing.tail_end_time;
                sr.stable_repeat_times = timing.repeat_times;
                sr.stable_score_path = timing.score_path;
                sr.stable_tick_times = timing.tick_times;
            }
        }
    }

    fn refresh_stable_spinner_requirements(&mut self) {
        let spinner_ratio = crate::health::difficulty_range(self.stable_od, 3.0, 5.0, 7.5);
        for (i, obj) in self.objects.iter().enumerate() {
            if let Some(rt) = self.runtime[i].spinner.as_mut() {
                let spinner_time = obj.end_time.trunc() as i64 - obj.start_time.trunc() as i64;
                rt.stable_requirement = if self.old_spinner_scoring {
                    ((spinner_time as f32 / 1000.0f32) as f64 * spinner_ratio) as i64
                } else {
                    ((spinner_time as f64 / 1000.0) * spinner_ratio) as i64
                };
            }
        }
    }

    fn refresh_stable_od_windows(&mut self) {
        self.stable_od = stable_modded_difficulty(self.base_od, self.easy, self.hard_rock, 1.4);
        self.stable_hit300 =
            crate::beatmap::difficulty_range(self.stable_od, 80.0, 50.0, 20.0) as i64;
        self.stable_hit100 =
            crate::beatmap::difficulty_range(self.stable_od, 140.0, 100.0, 60.0) as i64;
        self.stable_hit50 =
            crate::beatmap::difficulty_range(self.stable_od, 200.0, 150.0, 100.0) as i64;
        self.refresh_stable_spinner_requirements();
    }

    #[inline]
    fn stable_preempted(&self, obj: &ProcObject, t_i: i64) -> bool {
        t_i >= obj.start_time.trunc() as i64 - self.stable_preempt
    }

    #[inline]
    fn stable_stacked_position(&self, obj: &ProcObject) -> Vec2 {
        let stack_offset = obj.stack_height as f32 * self.stable_radius / 10.0;
        Vec2::new(obj.position.x - stack_offset, obj.position.y - stack_offset)
    }

    /// Sets the unmodded `.osu` HP/OD/CS used by osu!stable ScoreV1's
    /// difficulty multiplier (critical when HR clamps modded values to 10.0)
    /// and recomputes exact `f64`-scaled legacy hit windows.
    pub fn set_base_difficulty(&mut self, hp: f32, od: f32, cs: f32) {
        self.base_hp = hp;
        self.base_od = od;
        self.base_cs = cs;
        self.refresh_stable_od_windows();
    }

    /// Sets the unmodded `.osu` AR and recomputes exact `f64`-scaled legacy
    /// preempt time (`HR`/`EZ` applied in `f64`).
    pub fn set_base_ar(&mut self, ar: f32) {
        let ar_stable = stable_modded_difficulty(ar, self.easy, self.hard_rock, 1.4);
        self.stable_preempt =
            crate::beatmap::difficulty_range(ar_stable, 1800.0, 1200.0, 450.0) as i64;
    }

    fn score_multiplier_v1(&self) -> f64 {
        let (first_start, last_end) = match (self.objects.first(), self.objects.last()) {
            (Some(f), Some(l)) => (f.start_time, l.end_time),
            _ => return 1.0,
        };
        let pauses: i64 = self
            .breaks
            .iter()
            .filter(|&&(s, e)| {
                if self.old_stable_2015 {
                    e - s > 650.0
                } else {
                    e - s >= 650.0
                }
            })
            .map(|&(s, e)| (e - s) as i64)
            .sum();
        let drain_time = ((last_end as i64 - first_start as i64 - pauses) / 1000) as f32;
        let obj_factor = if drain_time > 0.0 {
            (self.objects.len() as f32 / drain_time * 8.0).clamp(0.0, 16.0)
        } else {
            16.0
        };
        crate::score::round_to_even(
            (self.base_hp as f64 + self.base_od as f64 + self.base_cs as f64 + obj_factor as f64)
                / 38.0
                * 5.0,
        )
    }

    fn stable_result_for(&self, t_i: i64, start_i: i64) -> HitResult {
        let d = (t_i - start_i).abs();
        if d < self.stable_hit300 {
            HitResult::Great
        } else if d < self.stable_hit100 {
            HitResult::Ok
        } else if d < self.stable_hit50 {
            HitResult::Meh
        } else {
            HitResult::Miss
        }
    }

    /// The OD hit windows (great/ok/meh, ms) used for this run.
    pub fn windows(&self) -> HitWindows {
        self.windows
    }

    /// Exact sub-step `DrawableSlider.Tracking` transitions `(time, tracking)`
    /// for object `obj_idx` while unjudged (empty for non-sliders).
    pub fn slider_tracking_events(&self, obj_idx: usize) -> &[(f64, bool)] {
        self.runtime
            .get(obj_idx)
            .map(|rt| rt.slider.tracking_events.as_slice())
            .unwrap_or(&[])
    }

    /// Accuracy for display/timeline: uses osu!stable basic-judgement
    /// accuracy (`300/100/50/miss`) ONLY for real stable replays
    /// (`is_legacy_replay && classic_slider_behaviour`), keeping lazer's
    /// weighted `ScoreProcessor::accuracy()` for lazer replays (including
    /// lazer `OsuModClassic`).
    pub fn display_accuracy(&self) -> f64 {
        if self.is_legacy_replay && self.classic_slider_behaviour {
            self.score.classic_accuracy()
        } else {
            self.score.accuracy()
        }
    }

    /// Count of combo-breaking slider breaks in osu!stable (legacy) mode.
    ///
    /// Returns `0` when `!is_legacy_replay || !classic_slider_behaviour`, so
    /// Lazer replays (including Lazer + `OsuModClassic`) stay isolated and
    /// match `osu-replay-render`.
    ///
    /// Within a non-missed slider (`result != Miss`), each contiguous run of
    /// `LargeTickMiss` events counts as one SB: consecutive misses merge into
    /// a single SB, while re-catching any nested hit (`LargeTickHit`,
    /// `SmallTickHit`, `SliderTailHit`) before another `LargeTickMiss` starts
    /// a new SB run. Full slider `Miss`es and tail-only `SmallTickMiss` drops
    /// are excluded.
    pub fn stable_slider_breaks(&self) -> i32 {
        if !self.is_legacy_replay || !self.classic_slider_behaviour {
            return 0;
        }
        let slider_missed_body: std::collections::HashSet<usize> = self
            .runtime
            .iter()
            .enumerate()
            .filter(|(idx, rt)| {
                matches!(self.objects[*idx].kind, ProcKind::Slider { .. })
                    && rt.result == Some(HitResult::Miss)
            })
            .map(|(idx, _)| idx)
            .collect();
        let mut in_break_run: std::collections::HashSet<usize> = std::collections::HashSet::new();
        let mut breaks = 0i32;
        for e in &self.timeline {
            if !matches!(self.objects[e.object_index].kind, ProcKind::Slider { .. })
                || slider_missed_body.contains(&e.object_index)
            {
                continue;
            }
            match e.result {
                HitResult::LargeTickMiss => {
                    if in_break_run.insert(e.object_index) {
                        breaks += 1;
                    }
                }
                HitResult::LargeTickHit | HitResult::SmallTickHit | HitResult::SliderTailHit => {
                    in_break_run.remove(&e.object_index);
                }
                _ => {}
            }
        }
        breaks
    }

    // ------------------------------------------------------------------
    // Judgement definitions
    // ------------------------------------------------------------------

    fn judgement_for(&self, obj_idx: usize, nested_idx: Option<usize>) -> (Judgement, bool) {
        match (&self.objects[obj_idx].kind, nested_idx) {
            (ProcKind::Circle, _) => (Judgement { max_result: HitResult::Great }, true),
            (ProcKind::Slider { nested, .. }, Some(n)) => match nested[n].kind {
                NestedKind::Head => {
                    if self.classic_slider_behaviour {
                        (Judgement { max_result: HitResult::LargeTickHit }, true)
                    } else {
                        (Judgement { max_result: HitResult::Great }, true)
                    }
                }
                NestedKind::Tick | NestedKind::Repeat => {
                    (Judgement { max_result: HitResult::LargeTickHit }, false)
                }
                NestedKind::Tail => {
                    if self.classic_slider_behaviour {
                        (Judgement { max_result: HitResult::SmallTickHit }, false)
                    } else {
                        (Judgement { max_result: HitResult::SliderTailHit }, false)
                    }
                }
            },
            (ProcKind::Slider { .. }, None) => {
                if self.classic_slider_behaviour {
                    (Judgement { max_result: HitResult::Great }, false)
                } else {
                    (Judgement { max_result: HitResult::IgnoreHit }, false)
                }
            }
            (ProcKind::Spinner { .. }, None) => (Judgement { max_result: HitResult::Great }, false),
            (ProcKind::Spinner { .. }, Some(n)) => {
                // n here is a tick index into the spinner tick list.
                if let ProcKind::Spinner { spins_required, .. } = &self.objects[obj_idx].kind {
                    let spins_for_bonus = spins_required + 2;
                    if n < spins_for_bonus {
                        (Judgement { max_result: HitResult::SmallBonus }, false)
                    } else {
                        (Judgement { max_result: HitResult::LargeBonus }, false)
                    }
                } else {
                    unreachable!()
                }
            }
        }
    }

    fn classic_combo_override(
        &self,
        obj_idx: usize,
        nested_idx: Option<usize>,
        result: HitResult,
    ) -> Option<bool> {
        if !self.is_legacy_replay || !self.classic_slider_behaviour {
            return None;
        }
        match (&self.objects[obj_idx].kind, nested_idx) {
            (ProcKind::Slider { nested, .. }, Some(n)) if nested[n].kind == NestedKind::Tail => {
                Some(result == HitResult::SmallTickHit)
            }
            (ProcKind::Slider { .. }, None) => Some(false),
            _ => None,
        }
    }

    // ------------------------------------------------------------------
    // Autoplay simulation (max statistics)
    // ------------------------------------------------------------------

    pub fn simulate_autoplay(&mut self) {
        let mut order: Vec<(usize, Option<usize>)> = Vec::new();
        for i in 0..self.objects.len() {
            match &self.objects[i].kind {
                ProcKind::Slider { nested, .. } => {
                    for n in 0..nested.len() {
                        order.push((i, Some(n)));
                    }
                }
                ProcKind::Spinner { ticks, .. } => {
                    for n in 0..ticks.len() {
                        order.push((i, Some(n)));
                    }
                }
                ProcKind::Circle => {}
            }
            order.push((i, None));
        }

        for (obj_idx, nested_idx) in order {
            let (judgement, has_windows) = self.judgement_for(obj_idx, nested_idx);
            let combo_override = self.classic_combo_override(obj_idx, nested_idx, judgement.max_result);
            self.score
                .apply_result_with_combo(judgement, judgement.max_result, 0.0, 0.0, has_windows, 1.0, combo_override);
        }

        self.score.store_maxima();
        self.score.reset();
    }

    // ------------------------------------------------------------------
    // Main loop
    // ------------------------------------------------------------------

    fn compute_stable_score_v2_maxima(&self) -> (f64, i64) {
        let mut combo: i64 = 0;
        let mut combo_part_max: f64 = 0.0;
        let mut max_hits: i64 = 0;
        for obj in &self.objects {
            match &obj.kind {
                ProcKind::Circle | ProcKind::Spinner { .. } => {
                    combo += 1;
                    combo_part_max += 300.0 * (1.0 + combo as f64 / 10.0);
                    max_hits += 1;
                }
                ProcKind::Slider { span_count, nested, .. } => {
                    let tick_count = nested.iter().filter(|n| n.kind == NestedKind::Tick).count();
                    for _ in 0..(span_count + 1) {
                        combo += 1;
                        combo_part_max += 30.0 * (1.0 + combo as f64 / 10.0);
                    }
                    for _ in 0..tick_count {
                        combo += 1;
                        combo_part_max += 10.0 * (1.0 + combo as f64 / 10.0);
                    }
                    combo_part_max += 300.0 * (1.0 + combo as f64 / 10.0);
                    max_hits += 1;
                }
            }
        }
        (combo_part_max, max_hits)
    }

    pub fn run(&mut self, frames: &[ReplayFrame]) {
        self.last_accepted_action = None;
        self.blocked_presses.clear();
        self.simulate_autoplay();
        if self.is_legacy_replay {
            if self.score_v2 {
                let (combo_part_max, max_hits) = self.compute_stable_score_v2_maxima();
                self.score
                    .configure_score_v2_stable(combo_part_max, max_hits, self.mod_mult_v1);
            } else {
                self.score
                    .configure_score_v1(self.score_multiplier_v1(), self.mod_mult_v1);
            }
        }

        let use_stable_replay_loop = self.is_legacy_replay
            && self.classic_slider_behaviour
            && !self.relax
            && !self.autopilot
            && !self.autoplay;

        let generated_auto;
        let sanitized_frames;
        let frames = if self.autoplay && frames.is_empty() {
            generated_auto = crate::auto::generate_from_objects(&self.objects, self.od, self.rate, false);
            &generated_auto[..]
        } else if !use_stable_replay_loop && frames.windows(2).any(|w| w[1].time < w[0].time) {
            let mut filtered = Vec::with_capacity(frames.len());
            let mut last_time = f64::NEG_INFINITY;
            for f in frames {
                if f.time < last_time {
                    continue;
                }
                last_time = f.time;
                filtered.push(f.clone());
            }
            sanitized_frames = filtered;
            &sanitized_frames[..]
        } else {
            frames
        };

        let first_start = self.objects.first().map(|o| o.start_time).unwrap_or(0.0);
        let first_preempt = self.objects.first().map(|o| o.time_preempt).unwrap_or(1200.0);
        let gameplay_start = first_start - first_preempt.max(2000.0);

        let last_needed = self
            .objects
            .iter()
            .map(|o| o.end_time)
            .fold(f64::NEG_INFINITY, f64::max)
            + MISS_WINDOW
            + 100.0;

        // Model of 60fps frame-stable playback (the exact FrameStabilityContainer
        // algorithm): the reference clock advances 1000/60 * rate ms per game
        // frame. Within a game frame, the container performs stability
        // iterations: each proposes min-clamped time (at most +1000/60 ahead of
        // the manual clock when the reference jumped too far, else the reference
        // itself), consumes at most one replay frame (updating at its exact
        // time), otherwise updates at the frame-span-clamped proposal. The loop
        // repeats while the manual clock is still behind the reference.
        // Align the 60Hz reference grid to map-time zero (phase-0
        // lattice). The grid phase decides which instents get evaluated,
        // and threshold-gated judgements (slider tails inside the -36ms
        // leniency with the cursor leaving the follow circle in the same
        // few ms) are phase-sensitive: the phase must be canonical to
        // match lazer's clock lattice, whose frames tick at multiples of
        // 1000/60 from zero.

        let frame_step = SIXTY_FRAME_TIME * if self.rate > 0.0 { self.rate } else { 1.0 };
        let grid_start = (gameplay_start / frame_step).ceil() * frame_step;
        let mut reference = grid_start;
        let mut manual = grid_start;
        self.prev_tick_time = Some(grid_start);
        self.next_spawn = 0;
        self.active_objects.clear();
        self.active_sliders.clear();
        let mut next_frame = 0usize;
        let mut ticks: u64 = 0;

        loop {
            if reference > last_needed && next_frame >= frames.len() {
                break;
            }
            ticks += 1;
            if ticks > 50_000_000 {
                break; // safety
            }

            reference += frame_step;

            if use_stable_replay_loop {
                // Mirror `danser-go`'s `processStable`: only run gameplay/slider
                // judgements on actual `.osr` replay frames (post-20190506 handling),
                // never on synthetic interpolated frames between replay frames.
                if next_frame < frames.len() {
                    while next_frame < frames.len() && frames[next_frame].time <= reference.floor() {
                        let f = &frames[next_frame];
                        let f_time = f.time.trunc();
                        let next_time = frames.get(next_frame + 1).map(|nf| nf.time.trunc());
                        next_frame += 1;
                        self.tick_stable_frame(
                            f_time,
                            Vec2::new(f.position.0, f.position.1),
                            f.left,
                            f.right,
                        );
                        // Pre-20190506 replays settle object ends on every ms until the next frame
                        // (`danser-go` `rcontroller.go:572-579`).
                        if self.old_post_handling {
                            if let Some(nt) = next_time {
                                let start_ms = f_time as i64 + 1;
                                let end_ms = nt as i64;
                                for local_ms in start_ms..end_ms {
                                    self.run_stable_post(local_ms as f64);
                                }
                            }
                        }
                    }
                } else {
                    let last_cursor = frames
                        .last()
                        .map(|f| Vec2::new(f.position.0, f.position.1))
                        .unwrap_or(Vec2::new(OBJECT_RADIUS_CENTER.0, OBJECT_RADIUS_CENTER.1));
                    self.tick_stable_frame(reference.floor(), last_cursor, false, false);
                }
            } else {
                // Stability iterations until the manual clock reaches the reference.
                // Keep outer visual snapshots on the 60Hz lattice while subdividing
                // active slider windows down to 1ms (`SLIDER_SUBSTEP_MS`) so continuous
                // tracking and -36ms tail checks do not miss short held intervals.
                loop {
                    let diff = reference - manual;
                    let stable_target = if diff.abs() > ALLOWED_IMPORTANT_TIME_SPAN {
                        manual + SIXTY_FRAME_TIME
                    } else {
                        reference
                    };
                    let mut proposed = if self.has_active_slider(stable_target)
                        && (stable_target - manual) > SLIDER_SUBSTEP_MS + 1e-9
                    {
                        manual + SLIDER_SUBSTEP_MS
                    } else {
                        stable_target
                    };
                    if let Some(ev_t) = self.next_active_slider_event_time(manual, proposed) {
                        proposed = ev_t;
                    }

                    let (update_time, consumed_range) = if next_frame < frames.len() && frames[next_frame].time <= proposed {
                        let start = next_frame;
                        let t = frames[start].time;
                        next_frame += 1;
                        // Batch only a same-timestamp (dt == 0) key-swap sequence where a key
                        // release drops to no gameplay keys held and is immediately followed by
                        // a press at the same integer ms (e.g. `k=1 -> 0 -> 2` in score
                        // 8174143057). Do NOT batch `0 -> k -> 0` (same-ms press + release),
                        // which must run `tick_objects` while the key is held before releasing,
                        // and do NOT batch non-key-change frames (`S -> C` / `S -> S`).
                        let start_is_release_to_empty = is_key_change_frame(frames, start)
                            && !frames[start].left
                            && !frames[start].right;
                        if start_is_release_to_empty
                            && next_frame < frames.len()
                            && frames[next_frame].time == t
                            && (frames[next_frame].left || frames[next_frame].right)
                        {
                            next_frame += 1;
                        }
                        (t, Some(start..next_frame))
                    } else {
                        let frame_start = if next_frame == 0 {
                            f64::NEG_INFINITY
                        } else {
                            frames[next_frame - 1].time
                        };
                        let frame_end = frames.get(next_frame).map(|f| f.time).unwrap_or(f64::INFINITY);
                        (proposed.min(frame_end).max(frame_start), None)
                    };

                    self.tick_at(frames, next_frame, update_time, consumed_range);
                    manual = update_time;

                    // timeBehind == 0 and no remaining frame at or before reference -> stop catch-up.
                    if update_time == reference
                        && !(next_frame < frames.len() && frames[next_frame].time <= reference)
                    {
                        break;
                    }
                }
            }

            // Visual snapshot at the end of the game frame (the state the
            // draw would present).
            let cursor = if self.autopilot {
                self.cursor
            } else {
                interpolate_cursor(frames, next_frame, reference)
            };
            let (left, right, smoke) = if self.relax && self.is_legacy_replay {
                let smoke = frames.get(next_frame.saturating_sub(1)).is_some_and(|f| next_frame > 0 && f.smoke);
                (self.pressed.contains(&Action::Left), self.pressed.contains(&Action::Right), smoke)
            } else {
                match frames.get(next_frame.saturating_sub(1)) {
                    Some(f) if next_frame > 0 => (f.left, f.right, f.smoke),
                    _ => (false, false, false),
                }
            };

            let mut sliders = Vec::new();
            let mut spinners = Vec::new();
            for (i, obj) in self.objects.iter().enumerate() {
                let in_visual_span = reference >= obj.start_time - obj.time_preempt
                    && reference <= obj.end_time + MISS_WINDOW;
                if !in_visual_span {
                    continue;
                }
                match &obj.kind {
                    ProcKind::Slider { .. } => {
                        sliders.push((i, self.runtime[i].slider.tracking));
                    }
                    ProcKind::Spinner { .. } => {
                        if let Some(rt) = &self.runtime[i].spinner {
                            spinners.push(SpinnerSnap {
                                object_index: i,
                                visual_rotation: rt.total_accumulated_rotation,
                                display_rotation: rt.display_rotation,
                                total_rotation: rt.total_rotation(),
                                spm: rt.spm,
                                tracking: rt.tracking,
                            });
                        }
                    }
                    ProcKind::Circle => {}
                }
            }

            self.snapshots.push(FrameSnap {
                time: reference,
                cursor,
                left,
                right,
                smoke,
                sliders,
                spinners,
            });
        }

        // Health processor pass (`HealthProcessor` + `DrainingHealthProcessor`
        // + `OsuHealthProcessor`): drain rate solved off the perfect-play
        // simulation, then the live timeline walked into an HP curve.
        self.health = self.build_health();
    }

    /// Runs one update at `update_time`; `next_frame` is the index of the next
    /// unconsumed replay frame. When `consumed_range` is `Some(range)`, every
    /// replay frame in `range` (one frame normally, or multiple consecutive
    /// `dt == 0` frames sharing `update_time`) has its cursor and button
    /// transitions applied in order before running a single object update pass.
    fn tick_at(
        &mut self,
        frames: &[ReplayFrame],
        next_frame: usize,
        update_time: f64,
        consumed_range: Option<std::ops::Range<usize>>,
    ) {
        if let Some(range) = consumed_range {
            for f in &frames[range] {
                self.apply_replay_input(
                    update_time,
                    Vec2::new(f.position.0, f.position.1),
                    f.left,
                    f.right,
                );
            }
        } else {
            // Interpolate cursor towards the next frame from the current one.
            self.cursor = if frames.is_empty() {
                Vec2::new(OBJECT_RADIUS_CENTER.0, OBJECT_RADIUS_CENTER.1)
            } else {
                let start_idx = next_frame.saturating_sub(1);
                let start = &frames[start_idx];
                match frames.get(next_frame) {
                    Some(end) => {
                        let span = end.time - start.time;
                        if span <= 0.0 {
                            Vec2::new(start.position.0, start.position.1)
                        } else {
                            Vec2::lerp(
                                Vec2::new(start.position.0, start.position.1),
                                Vec2::new(end.position.0, end.position.1),
                                (update_time - start.time) / span,
                            )
                        }
                    }
                    None => Vec2::new(start.position.0, start.position.1),
                }
            };
        }

        self.tick_objects(update_time);
    }

    /// Applies one replay frame's cursor position and button state transitions
    /// (release before press, Left before Right) without running object updates.
    /// Keeping input dispatch separate from [`Self::tick_objects`] lets
    /// consecutive `dt == 0` frames finish switching keys before
    /// `SliderInputManager.Update()` checks whether tracking dropped.
    fn apply_replay_input(&mut self, t: f64, cursor: Vec2, left: bool, right: bool) {
        // In osu!lazer, `OsuFramedReplayInputHandler` applies `MousePositionAbsoluteInput`
        // directly to `OsuInputManager` (bypassing `AllowUserCursorMovement`) before
        // `OnPressed`, and `OsuModAutopilot.Update` then overrides the cursor in
        // `Playfield.Update()` before object updates.
        self.cursor = cursor;

        if self.relax && self.is_legacy_replay {
            return;
        }

        let mut new_pressed = Vec::new();
        if left {
            new_pressed.push(Action::Left);
        }
        if right {
            new_pressed.push(Action::Right);
        }

        // Release unpressed actions first, then apply each newly pressed action
        // one by one in action order (left before right) so simultaneous presses
        // expose only the active key to `OnPressed` handlers
        // (`ReplayState<OsuAction>.Apply`).
        self.pressed.retain(|a| new_pressed.contains(a));

        for action in [Action::Left, Action::Right] {
            if new_pressed.contains(&action) && !self.pressed.contains(&action) {
                // `KeyBindingContainer.PropagatePressed` adds to `pressedActions` BEFORE
                // `InputInterceptor.OnPressed`, so `SliderInputManager` and `DrawableSpinner`
                // still observe the held action even when gameplay press dispatch is blocked.
                self.pressed.push(action);
                if !self.input_blocking_active() || self.check_input_block(t, action) {
                    self.dispatch_press(t, action);
                }
            }
        }
    }

    fn tick_objects(&mut self, t: f64) {
        // Playfield.Update() runs after OsuInputManager and before HitObjectContainer children.
        if self.input_blocking_active()
            && self.last_accepted_action.is_some()
            && self.in_non_gameplay_period(t)
        {
            self.last_accepted_action = None;
        }
        if self.autopilot {
            self.update_autopilot(t);
        }
        if self.relax && self.is_legacy_replay {
            self.update_relax(t);
        }

        // Spawn newly alive objects into `active_objects` keeping `update_order`
        // (start_time DESC, index DESC).
        while self.next_spawn < self.spawn_order.len() {
            let idx = self.spawn_order[self.next_spawn];
            let obj = &self.objects[idx];
            if obj.start_time - obj.time_preempt > t {
                break;
            }
            self.next_spawn += 1;
            let pos = self.active_objects.partition_point(|&other| {
                self.objects[other]
                    .start_time
                    .total_cmp(&self.objects[idx].start_time)
                    .then(other.cmp(&idx))
                    == std::cmp::Ordering::Greater
            });
            self.active_objects.insert(pos, idx);
            if self.objects[idx].is_slider() {
                self.active_sliders.push(idx);
            }
        }

        for k in 0..self.active_objects.len() {
            let obj_idx = self.active_objects[k];
            match &self.objects[obj_idx].kind {
                ProcKind::Circle => self.circle_update(obj_idx, t),
                ProcKind::Slider { .. } => self.slider_update(obj_idx, t),
                ProcKind::Spinner { .. } => self.spinner_update(obj_idx, t),
            }
        }

        let mut write = 0;
        for read in 0..self.active_objects.len() {
            let idx = self.active_objects[read];
            if !self.is_object_done(idx, t) {
                self.active_objects[write] = idx;
                write += 1;
            }
        }
        self.active_objects.truncate(write);

        let mut write = 0;
        for read in 0..self.active_sliders.len() {
            let idx = self.active_sliders[read];
            if !self.slider_all_judged(idx) {
                self.active_sliders[write] = idx;
                write += 1;
            }
        }
        self.active_sliders.truncate(write);

        self.prev_tick_time = Some(t);
    }

    // ------------------------------------------------------------------
    // Stable replay simulation (danser-go `processStable` semantics)
    // ------------------------------------------------------------------

    fn tick_stable_frame(&mut self, t: f64, cursor: Vec2, left: bool, right: bool) {
        self.cursor = cursor;

        // `OsuRuleSet.UpdateClickFor` button transition tracking.
        let left_cond = !self.stable_keys.prev_left && left;
        let right_cond = !self.stable_keys.prev_right && right;
        self.stable_keys.left_cond = left_cond;
        self.stable_keys.right_cond = right_cond;

        if self.stable_keys.prev_left != left || self.stable_keys.prev_right != right {
            self.stable_keys.game_down_state = left || right;
            self.stable_keys.last_button2 = self.stable_keys.last_button;
            self.stable_keys.last_button = self.stable_keys.mouse_down_button;
            self.stable_keys.mouse_down_button = (if left { 1 } else { 0 }) | (if right { 2 } else { 0 });
        }

        self.pressed.clear();
        if left {
            self.pressed.push(Action::Left);
        }
        if right {
            self.pressed.push(Action::Right);
        }

        // Phase 1: UpdateClickFor (`danser-go` single pass over both edges)
        if left_cond || right_cond {
            self.dispatch_clicks_stable(t, left_cond, right_cond);
        }

        self.stable_keys.prev_left = left;
        self.stable_keys.prev_right = right;

        // Phase 2: UpdateNormalFor — select the single active non-zero-length
        // object with `StartTime <= t && (EndTime >= t || !judged)`.
        let order = self.input_order.clone();
        let t_i = t as i64;
        let active_obj = order.iter().copied().find(|&obj_idx| {
            let obj = &self.objects[obj_idx];
            if !self.stable_preempted(obj, t_i) {
                return false;
            }
            let start_i = obj.start_time.trunc() as i64;
            let end_i = if matches!(obj.kind, ProcKind::Slider { .. }) {
                self.runtime[obj_idx].slider.stable_end_time as i64
            } else {
                obj.end_time.trunc() as i64
            };
            start_i != end_i
                && start_i <= t_i
                && (end_i >= t_i || !self.runtime[obj_idx].judged)
        });
        if let Some(obj_idx) = active_obj {
            match &self.objects[obj_idx].kind {
                ProcKind::Slider { .. } => self.slider_update_normal_stable(obj_idx, t),
                ProcKind::Spinner { .. } => self.spinner_update_stable(obj_idx, t),
                ProcKind::Circle => {}
            }
        }

        // Phase 3: UpdatePostFor
        self.run_stable_post(t);

        self.stable_last_frame_time = Some(t);
        self.prev_tick_time = Some(t);
    }

    fn run_stable_post(&mut self, t: f64) {
        let t_i = t as i64;
        let order = self.input_order.clone();
        for &obj_idx in &order {
            if !self.stable_preempted(&self.objects[obj_idx], t_i) {
                continue;
            }
            match &self.objects[obj_idx].kind {
                ProcKind::Circle => {
                    if !self.runtime[obj_idx].judged {
                        let start_i = self.objects[obj_idx].start_time.trunc() as i64;
                        if t_i > start_i + self.stable_hit50 {
                            let time_offset = t - start_i as f64;
                            let judgement = Judgement { max_result: HitResult::Great };
                            let result = judgement.min_result();
                            self.runtime[obj_idx].judged = true;
                            self.runtime[obj_idx].result = Some(result);
                            self.apply_score(obj_idx, None, judgement, result, t, time_offset, true, "circle");
                        }
                    }
                }
                ProcKind::Slider { .. } => self.slider_update_post_stable(obj_idx, t),
                ProcKind::Spinner { .. } => self.spinner_update_post_stable(obj_idx, t),
            }
        }
    }

    /// Active objects matching `danser-go`'s `OsuRuleSet.processed`:
    /// entered by preempt time and not yet completely removed by `UpdatePost`.
    fn alive_stable(&self, t_i: i64) -> Vec<usize> {
        self.input_order
            .iter()
            .copied()
            .filter(|&i| {
                let obj = &self.objects[i];
                if !self.stable_preempted(obj, t_i) {
                    return false;
                }
                match &obj.kind {
                    ProcKind::Slider { .. } => {
                        let head_judged = head_index_of(obj)
                            .map(|hi| self.runtime[i].nested_judged[hi])
                            .unwrap_or(true);
                        !self.runtime[i].judged || !head_judged
                    }
                    _ => !self.runtime[i].judged,
                }
            })
            .collect()
    }

    /// Era-aware clickability / notelock check for legacy replays (2015 vs 2016+).
    fn can_be_hit_stable(&self, obj_idx: usize, is_circle: bool, t: f64) -> ClickAction {
        let t_i = t as i64;
        let processed = self.alive_stable(t_i);

        if is_circle {
            // Check the immediate predecessor in `input_order` (including already-judged
            // objects): ignore when it is stacked (`stack_height > 0`), visible within
            // `[start - preempt, end + 240]`, and unjudged.
            if let Some(pos) = self.input_order.iter().position(|&i| i == obj_idx) {
                if pos > 0 {
                    let prev = self.input_order[pos - 1];
                    let prev_obj = &self.objects[prev];
                    let prev_end_i = if matches!(prev_obj.kind, ProcKind::Slider { .. }) {
                        self.runtime[prev].slider.stable_end_time as i64
                    } else {
                        prev_obj.end_time.trunc() as i64
                    };
                    let prev_visible =
                        self.stable_preempted(prev_obj, t_i) && t_i <= prev_end_i + 240;
                    if prev_visible && prev_obj.stack_height > 0 && !self.runtime[prev].judged {
                        return ClickAction::Ignore;
                    }
                }
            }
        }

        let target_start_i = self.objects[obj_idx].start_time.trunc() as i64;
        if self.old_stable_2015 {
            // 2015 notelock: lock if an earlier unjudged object still satisfies
            // `g.StartTime + HitWindow50 > t`.
            for &g in &processed {
                let g_start_i = self.objects[g].start_time.trunc() as i64;
                if g_start_i + self.stable_hit50 > t_i && !self.runtime[g].judged {
                    if g_start_i < target_start_i && g != obj_idx {
                        return ClickAction::Shake;
                    }
                    break;
                }
            }
        } else {
            for &g in &processed {
                if !self.runtime[g].judged {
                    if g != obj_idx {
                        let g_end_i = if matches!(self.objects[g].kind, ProcKind::Slider { .. }) {
                            self.runtime[g].slider.stable_end_time as i64
                        } else {
                            self.objects[g].end_time.trunc() as i64
                        };
                        if g_end_i + 3 < target_start_i {
                            return ClickAction::Shake;
                        }
                    } else {
                        break;
                    }
                }
            }
        }

        let hit_range_i: i64 = if self.autopilot { 200 } else { 400 };
        if (t_i - target_start_i).abs() >= hit_range_i {
            ClickAction::Shake
        } else {
            ClickAction::Hit
        }
    }

    fn dispatch_clicks_stable(&mut self, t: f64, left_cond: bool, right_cond: bool) {
        if left_cond {
            self.presses.push((t, self.cursor));
        }
        if right_cond {
            self.presses.push((t, self.cursor));
        }

        let mut left_cond_e = left_cond;
        let mut right_cond_e = right_cond;
        let t_i = t as i64;
        let hit_r = if self.autopilot { 100.0f32 } else { self.stable_radius };
        let hit_r_sq = crate::stable_slider::mul87(hit_r, hit_r);

        for obj_idx in self.alive_stable(t_i) {
            if !left_cond_e && !right_cond_e {
                break;
            }

            let obj = &self.objects[obj_idx];
            match &obj.kind {
                ProcKind::Circle => {
                    if self.runtime[obj_idx].judged {
                        continue;
                    }
                    let start_i = obj.start_time.trunc() as i64;
                    if t_i > start_i + self.stable_hit50 {
                        continue;
                    }
                    let hovered =
                        crate::stable_slider::dst_sq87(self.cursor, self.stable_stacked_position(obj))
                            <= hit_r_sq;
                    if !hovered {
                        continue;
                    }

                    let click_action = self.can_be_hit_stable(obj_idx, true, t);
                    if click_action == ClickAction::Hit {
                        let time_offset = (t_i - start_i) as f64;
                        let result = self.stable_result_for(t_i, start_i);
                        if left_cond_e {
                            left_cond_e = false;
                        } else {
                            right_cond_e = false;
                        }
                        let max_judgement = Judgement { max_result: HitResult::Great };
                        self.runtime[obj_idx].judged = true;
                        self.runtime[obj_idx].result = Some(result);
                        self.apply_score(obj_idx, None, max_judgement, result, t, time_offset, true, "circle");
                        if self.old_stable_2015 {
                            break;
                        }
                    } else {
                        // Notelock / shake consumes BOTH pending key edges (`danser-go` `circle.go`).
                        if click_action == ClickAction::Shake {
                            self.shakes.push(ShakeEvent { time: t, object_index: obj_idx, is_head: false });
                        }
                        break;
                    }
                }
                ProcKind::Slider { .. } => {
                    // A slider remains selectable while `!judged && t <= StartTime + Hit50`.
                    if self.runtime[obj_idx].judged {
                        continue;
                    }
                    let start_i = obj.start_time.trunc() as i64;
                    if t_i > start_i + self.stable_hit50 {
                        continue;
                    }
                    let head_idx = match head_index_of(obj) {
                        Some(hi) => hi,
                        None => continue,
                    };
                    let head_judged = self.runtime[obj_idx].nested_judged[head_idx];
                    let hovered =
                        crate::stable_slider::dst_sq87(self.cursor, self.stable_stacked_position(obj))
                            <= hit_r_sq;
                    if !hovered {
                        continue;
                    }

                    let click_action = self.can_be_hit_stable(obj_idx, false, t);
                    if click_action == ClickAction::Hit {
                        if head_judged {
                            // Slider remains selectable within `Hit50` even after the head is hit,
                            // absorbing subsequent clicks.
                            break;
                        }
                        let head_start_i = head_start(obj).trunc() as i64;
                        let base = self.stable_result_for(t_i, head_start_i);
                        let action = if left_cond_e {
                            Action::Left
                        } else {
                            Action::Right
                        };
                        let result = if hit_result_ext::is_hit(base) {
                            HitResult::LargeTickHit
                        } else {
                            HitResult::LargeTickMiss
                        };
                        let down_button = if action == Action::Left { 1 } else { 2 };
                        self.runtime[obj_idx].slider.stable_down_button = down_button;
                        self.runtime[obj_idx].slider.stable_head_base_result = Some(base);
                        if self.runtime[obj_idx].slider.head_hit_action.is_none() {
                            self.runtime[obj_idx].slider.head_hit_action = Some(action);
                        }
                        let max_judgement = Judgement { max_result: HitResult::LargeTickHit };
                        self.set_nested_result(obj_idx, head_idx, result, t, max_judgement, true, "head");
                        // Hitting a slider head leaves the slider active (`!judged`), so a
                        // second queued click on the same frame re-selects it and is absorbed.
                        break;
                    } else {
                        // Notelock / shake consumes BOTH pending key edges (`danser-go` `slider.go`).
                        if click_action == ClickAction::Shake {
                            self.shakes.push(ShakeEvent { time: t, object_index: obj_idx, is_head: true });
                        }
                        break;
                    }
                }
                ProcKind::Spinner { .. } => continue,
            }
        }
    }

    fn slider_update_normal_stable(&mut self, obj_idx: usize, t: f64) {
        let t_i = t as i64;
        let start_i = self.objects[obj_idx].start_time.trunc() as i64;
        if t_i < start_i || self.runtime[obj_idx].judged {
            return;
        }

        let sk = &self.stable_keys;
        let mouse_down_acceptable_swap = sk.game_down_state
            && !(sk.last_button == 3 && sk.last_button2 == sk.mouse_down_button);

        let mut mouse_down_acceptable = false;
        if sk.game_down_state {
            let cur_down = self.runtime[obj_idx].slider.stable_down_button;
            if cur_down == 0 || (sk.mouse_down_button != 3 && mouse_down_acceptable_swap) {
                let new_down = if sk.left_cond {
                    1
                } else if sk.right_cond {
                    2
                } else {
                    sk.mouse_down_button
                };
                self.runtime[obj_idx].slider.stable_down_button = new_down;
                mouse_down_acceptable = true;
            } else if (sk.mouse_down_button & cur_down) > 0 {
                mouse_down_acceptable = true;
            }
        } else {
            self.runtime[obj_idx].slider.stable_down_button = 0;
        }
        mouse_down_acceptable = mouse_down_acceptable || mouse_down_acceptable_swap;

        let was_sliding = self.runtime[obj_idx].slider.tracking;
        let ball = {
            let obj = &self.objects[obj_idx];
            let duration = match &obj.kind {
                ProcKind::Slider { duration, .. } => *duration,
                _ => return,
            };
            crate::stable_slider::stable_score_path_position(
                &self.runtime[obj_idx].slider.stable_score_path,
                t,
                self.hard_rock,
                obj.stack_height,
                self.stable_radius,
            )
            .unwrap_or_else(|| {
                let progress = if duration > 0.0 {
                    ((t - obj.start_time) / duration).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                obj.stacked_position() + path_position_at(obj, progress)
            })
        };

        let mut radius = self.stable_radius;
        if was_sliding {
            radius = crate::stable_slider::mul87(radius, FOLLOW_AREA);
        }
        let in_area = crate::stable_slider::dst_sq87(self.cursor, ball)
            < crate::stable_slider::mul87(radius, radius);
        let allowable = mouse_down_acceptable && in_area;

        if allowable && !was_sliding {
            self.runtime[obj_idx].slider.tracking = true;
            self.runtime[obj_idx].slider.slide_start = Some(t);
            self.runtime[obj_idx].slider.tracking_events.push((t, true));
        }

        // `processTicksStable`: evaluate at most ONE passed unjudged non-head
        // nested point per replay frame (`danser-go` `slider.go:324-354`).
        // When a single frame crosses multiple points, a hit awards the score
        // type of the last passed point (`+30` if a repeat/tail was also passed).
        let (next_passed_point, last_passed_kind): (Option<(usize, i64, NestedKind)>, Option<NestedKind>) = {
            let obj = &self.objects[obj_idx];
            let mut first = None;
            let mut last_kind = None;
            for (i, n) in nested_of(obj).iter().enumerate() {
                if n.kind == NestedKind::Head {
                    continue;
                }
                let pt_i = stable_nested_point_time(obj, n, &self.runtime[obj_idx].slider) as i64;
                if pt_i <= t_i {
                    last_kind = Some(n.kind);
                    if first.is_none() && !self.runtime[obj_idx].nested_judged[i] {
                        first = Some((i, pt_i, n.kind));
                    }
                }
            }
            (first, last_kind)
        };

        if let Some((n_idx, point_time_i, first_kind)) = next_passed_point {
            let slide_ok = self.runtime[obj_idx]
                .slider
                .slide_start
                .is_some_and(|s| (s as i64) <= point_time_i);
            if allowable && slide_ok {
                let tick_override = if first_kind == NestedKind::Tick
                    && matches!(last_passed_kind, Some(NestedKind::Repeat | NestedKind::Tail))
                {
                    Some(false)
                } else {
                    None
                };
                self.nested_hit_forcefully_with_tick_override(obj_idx, n_idx, t, tick_override);
            } else {
                self.nested_miss_forcefully(obj_idx, n_idx, t);
            }
        }

        let has_remaining_non_head = {
            let obj = &self.objects[obj_idx];
            nested_of(obj)
                .iter()
                .enumerate()
                .any(|(i, n)| n.kind != NestedKind::Head && !self.runtime[obj_idx].nested_judged[i])
        };

        if !allowable && self.runtime[obj_idx].slider.tracking && has_remaining_non_head {
            self.runtime[obj_idx].slider.tracking = false;
            self.runtime[obj_idx].slider.tracking_events.push((t, false));
        }
    }

    fn slider_update_post_stable(&mut self, obj_idx: usize, t: f64) {
        if let Some(end) = self.runtime[obj_idx].slider.head_lifetime_end {
            if t >= end {
                self.runtime[obj_idx].slider.head_expired = true;
            }
        }

        let start_i = self.objects[obj_idx].start_time.trunc() as i64;
        let end_i = self.runtime[obj_idx].slider.stable_end_time as i64;
        let t_i = t as i64;

        // `Slider.processHeadMiss` (`danser-go` `slider.go:425-451`):
        // Runs even AFTER `self.runtime[obj_idx].judged` is true so ultra-short
        // sliders (`end < start + Hit50`) emit the delayed head miss and combo reset
        // once `t > start_i + stable_hit50`.
        if let Some(head_idx) = head_index_of(&self.objects[obj_idx]) {
            if !self.runtime[obj_idx].nested_judged[head_idx] && t_i > start_i + self.stable_hit50 {
                let (judgement, has_windows) = self.judgement_for(obj_idx, Some(head_idx));
                let result = judgement.min_result();
                self.set_nested_result(obj_idx, head_idx, result, t, judgement, has_windows, "head");
            }
        }

        // `Slider.UpdatePostFor` body settlement (`danser-go` `slider.go:370-423`).
        // Intentionally leaves an unhit head's `nested_judged` false so `processHeadMiss`
        // fires later when `t_i > start_i + stable_hit50`.
        if !self.runtime[obj_idx].judged && t_i >= end_i {
            let (judgement, has_windows) = self.judgement_for(obj_idx, None);
            let nested_len = self.runtime[obj_idx].nested_judged.len();
            let hit_ticks = self.runtime[obj_idx]
                .nested_results
                .iter()
                .filter(|r| r.map(hit_result_ext::is_hit).unwrap_or(false))
                .count();

            let result = if self.score_v2 {
                // ScoreV2: slider body accuracy is capped by the slider head's base timing judgement.
                let head_base = self.runtime[obj_idx].slider.stable_head_base_result;
                if hit_ticks == nested_len && head_base == Some(HitResult::Great) {
                    HitResult::Great
                } else if hit_ticks > 0
                    && (hit_ticks as f64 / nested_len as f64) >= 0.5
                    && matches!(head_base, Some(HitResult::Great | HitResult::Ok))
                {
                    HitResult::Ok
                } else if hit_ticks > 0 {
                    HitResult::Meh
                } else {
                    HitResult::Miss
                }
            } else if hit_ticks == nested_len {
                HitResult::Great
            } else if hit_ticks == 0 {
                HitResult::Miss
            } else {
                let hit_fraction = hit_ticks as f64 / nested_len as f64;
                if hit_fraction >= 0.5 {
                    HitResult::Ok
                } else {
                    HitResult::Meh
                }
            };

            self.runtime[obj_idx].judged = true;
            self.runtime[obj_idx].result = Some(result);
            self.apply_score(obj_idx, None, judgement, result, t, 0.0, has_windows, "slider");
        }
    }

    // ------------------------------------------------------------------
    // Input dispatch
    // ------------------------------------------------------------------

    fn dispatch_press(&mut self, t: f64, action: Action) {
        self.presses.push((t, self.cursor));
        for obj_idx in self.input_order.clone() {
            let obj = &self.objects[obj_idx];
            if t < obj.start_time - obj.time_preempt {
                // Not alive yet - receptor doesn't exist.
                continue;
            }

            // Only circles and slider heads have hit receptors.
            let (is_head, receptor_pos, radius) = match &obj.kind {
                ProcKind::Circle => (false, obj.stacked_position(), obj.radius),
                ProcKind::Slider { .. } if head_index_of(obj).is_some() => {
                    (true, obj.stacked_position(), obj.radius)
                }
                _ => continue,
            };

            // CanBeHit + DrawableSliderHead alive in headContainer input queue
            let can_be_hit = if is_head {
                if self.classic_note_lock {
                    // blockInputToObjectsUnderSliderHead: CanBeHit = !slider.AllJudged,
                    // and `DrawableSliderHead` ignores `IsPresent` for input propagation,
                    // staying in the input queue until `headContainer.UpdateChildrenLife()`
                    // removes it after `t >= LifetimeEnd`.
                    !self.slider_all_judged(obj_idx) && !self.runtime[obj_idx].slider.head_expired
                } else {
                    !self.nested_is_judged(obj_idx, head_index_of(&self.objects[obj_idx]).unwrap())
                }
            } else {
                !self.runtime[obj_idx].judged
            };

            if !can_be_hit {
                continue;
            }

            // IsHovered: within circle radius.
            let hovered = Vec2::distance(self.cursor, receptor_pos) <= radius;
            if !hovered {
                continue;
            }

            // The receptor consumes the press and attempts the hit.
            self.circle_hit_attempt(obj_idx, is_head, t, action);
            break;
        }
    }

    fn circle_hit_attempt(&mut self, obj_idx: usize, is_head: bool, t: f64, action: Action) {
        self.circle_hit_attempt_inner(obj_idx, is_head, t);
        // HitReceptor records the FIRST hover-press action AFTER `Hit()`
        // returns, regardless of the judgement outcome (`Hit(); HitAction ??= e.Action;`).
        if is_head && self.runtime[obj_idx].slider.head_hit_action.is_none() {
            self.runtime[obj_idx].slider.head_hit_action = Some(action);
        }
    }

    fn circle_hit_attempt_inner(&mut self, obj_idx: usize, is_head: bool, t: f64) {
        // UpdateResult: already-judged objects never re-judge.
        if is_head {
            let head_idx = head_index_of(&self.objects[obj_idx]).unwrap();
            if self.runtime[obj_idx].nested_judged[head_idx] {
                return;
            }
        } else if self.runtime[obj_idx].judged {
            return;
        }

        let start_time = if is_head {
            head_start(&self.objects[obj_idx])
        } else {
            self.objects[obj_idx].start_time
        };
        let time_offset = t - start_time;

        // DrawableSliderHead.ResultFor override for classic behaviour.
        let result = if is_head && self.classic_slider_behaviour {
            let base = self.windows.result_for(time_offset);
            if hit_result_ext::is_hit(base) {
                HitResult::LargeTickHit
            } else {
                HitResult::LargeTickMiss
            }
        } else {
            self.windows.result_for(time_offset)
        };

        let click_action = self.check_hittable(obj_idx, is_head, t, result);
        if result == HitResult::None || click_action != ClickAction::Hit {
            // Shake - no judgement. `DrawableHitCircle.CheckForResult`
            // shakes on `ClickAction.Shake` even when the result is `None`
            // (result == None makes the policy return Shake), and the
            // slider head also shakes the parent slider body.
            if click_action == ClickAction::Shake {
                self.shakes.push(ShakeEvent { time: t, object_index: obj_idx, is_head });
            }
            if is_head {
                // PostProcessHeadJudgement still runs (but requires judged hit).
            }
            return;
        }

        // Apply the result.
        let (max_judgement, has_windows) = if is_head {
            if self.classic_slider_behaviour {
                (Judgement { max_result: HitResult::LargeTickHit }, true)
            } else {
                (Judgement { max_result: HitResult::Great }, true)
            }
        } else {
            (Judgement { max_result: HitResult::Great }, true)
        };

        let label = if is_head { "head" } else { "circle" };
        if is_head {
            let head_idx = head_index_of(&self.objects[obj_idx]).unwrap();

            // Nested slider heads are DrawableHitCircle too: their OnNewResult
            // bubbles to the playfield, so HandleHit's forced misses apply
            // before the head's own scoring (same ordering as circles; fires
            // for any judged result, including Miss).
            if !self.classic_note_lock {
                self.start_time_ordered_handle_hit(obj_idx, t);
            }

            self.set_nested_result(obj_idx, head_idx, result, t, max_judgement, has_windows, label);
            self.post_process_head_judgement(obj_idx, t);
        } else {
            self.runtime[obj_idx].judged = true;
            self.runtime[obj_idx].result = Some(result);

            // `OsuPlayfield.onNewResult` -> hitPolicy.HandleHit runs while the
            // hit's result propagates, so its forced misses reach the score
            // processor BEFORE the triggering hit itself.
            if !self.classic_note_lock {
                self.start_time_ordered_handle_hit(obj_idx, t);
            }

            self.apply_score(
                obj_idx,
                None,
                max_judgement,
                result,
                t,
                time_offset,
                has_windows,
                label,
            );
        }
    }

    fn post_process_head_judgement(&mut self, obj_idx: usize, t: f64) {
        let head_idx = head_index_of(&self.objects[obj_idx]).unwrap();
        let head_hit = self.runtime[obj_idx].nested_results[head_idx]
            .map(|r| hit_result_ext::is_hit(r))
            .unwrap_or(false);
        if !head_hit {
            return;
        }

        if !self.is_mouse_in_follow_area(obj_idx, t, true) {
            return;
        }

        let mouse_in_slider = self.cursor - self.objects[obj_idx].stacked_position();

        // Determine whether all ticks so far are in range of the expanded follow area.
        let mut all_ticks_in_range = true;

        {
            let obj = &self.objects[obj_idx];
            let (duration, radius) = match &obj.kind {
                ProcKind::Slider { duration, .. } => (*duration, obj.radius * FOLLOW_AREA),
                _ => return,
            };

            let nested = nested_of(obj);
            for (i, n) in nested.iter().enumerate() {
                if self.runtime[obj_idx].nested_judged[i] {
                    continue;
                }
                if n.time > t {
                    break;
                }

                let object_progress = ((n.time - obj.start_time) / duration).clamp(0.0, 1.0);
                let object_position = path_position_at(obj, object_progress);

                if (object_position - mouse_in_slider).length_squared() > radius * radius {
                    all_ticks_in_range = false;
                    break;
                }
            }
        }

        // Collect the pending nested objects to judge, then apply.
        let mut to_judge: Vec<usize> = Vec::new();
        {
            let nested = nested_of(&self.objects[obj_idx]);
            for (i, n) in nested.iter().enumerate() {
                if self.runtime[obj_idx].nested_judged[i] {
                    continue;
                }
                if n.time > t {
                    break;
                }
                to_judge.push(i);
            }
        }

        for i in to_judge {
            if all_ticks_in_range {
                self.nested_hit_forcefully(obj_idx, i, t);
            } else {
                self.nested_miss_forcefully(obj_idx, i, t);
            }
        }

        // Enable tracking if appropriate.
        self.update_tracking_with(obj_idx, t, all_ticks_in_range || self.is_mouse_in_follow_area(obj_idx, t, false));
    }

    // ------------------------------------------------------------------
    // Hit policies
    // ------------------------------------------------------------------

    fn alive_top_level(&self, t: f64) -> Vec<usize> {
        // AliveObjects: ordered by start time (stable).
        self.input_order
            .iter()
            .copied()
            .filter(|&i| t >= self.objects[i].start_time - self.objects[i].time_preempt)
            .collect()
    }

    fn check_hittable(&self, obj_idx: usize, is_head: bool, time: f64, result: HitResult) -> ClickAction {
        if self.classic_note_lock {
            self.legacy_check_hittable(obj_idx, is_head, time, result)
        } else {
            self.start_time_ordered_check_hittable(obj_idx, is_head, time, result)
        }
    }

    /// `LegacyHitPolicy.CheckHittable`.
    fn legacy_check_hittable(&self, obj_idx: usize, is_head: bool, time: f64, result: HitResult) -> ClickAction {
        let alive = self.alive_top_level(time);
        let start_time = if is_head {
            head_start(&self.objects[obj_idx])
        } else {
            self.objects[obj_idx].start_time
        };

        let index = if !is_head {
            alive.iter().position(|&i| i == obj_idx)
        } else {
            None
        };

        if let Some(index) = index {
            if index > 0 {
                let prev = alive[index - 1];
                if self.objects[prev].stack_height > 0 && !self.top_level_all_judged(prev) {
                    return ClickAction::Ignore;
                }
            }
        }

        if result == HitResult::None {
            return ClickAction::Shake;
        }

        for &test in &alive {
            if self.top_level_all_judged(test) {
                continue;
            }

            // Nested objects (slider heads) never match a top-level object, so
            // the loop checks every alive top-level object for them.
            if !is_head && test == obj_idx {
                break;
            }

            if self.objects[test].end_time + 3.0 < start_time {
                return ClickAction::Shake;
            }
        }

        let hittable_range = if self.autopilot {
            MISS_WINDOW - 200.0
        } else {
            MISS_WINDOW
        };
        if (start_time - time).abs() < hittable_range {
            ClickAction::Hit
        } else {
            ClickAction::Shake
        }
    }

    /// `StartTimeOrderedHitPolicy.CheckHittable`.
    fn start_time_ordered_check_hittable(&self, obj_idx: usize, is_head: bool, time: f64, result: HitResult) -> ClickAction {
        let target = if is_head {
            head_start(&self.objects[obj_idx])
        } else {
            self.objects[obj_idx].start_time
        };

        let mut blocking: Option<(usize, Option<usize>)> = None;
        for &i in &self.input_order {
            let obj = &self.objects[i];
            if obj.start_time >= target {
                break;
            }

            // The top-level object itself.
            if matches!(obj.kind, ProcKind::Circle) {
                blocking = Some((i, None));
            }

            if let ProcKind::Slider { nested, .. } = &obj.kind {
                for (n, nested_obj) in nested.iter().enumerate() {
                    if nested_obj.time >= target {
                        break;
                    }
                    if nested_obj.kind == NestedKind::Head {
                        blocking = Some((i, Some(n)));
                    }
                }
            }
        }

        if let Some((b_obj, b_nested)) = blocking {
            let judged = match b_nested {
                None => self.runtime[b_obj].judged,
                Some(n) => self.runtime[b_obj].nested_judged[n],
            };
            let b_start = match b_nested {
                None => self.objects[b_obj].start_time,
                Some(n) => nested_of(&self.objects[b_obj])[n].time,
            };
            if !judged && time < b_start {
                return ClickAction::Shake;
            }
        }

        if result == HitResult::None {
            return ClickAction::Shake;
        }

        ClickAction::Hit
    }

    /// `StartTimeOrderedHitPolicy.HandleHit` - called after a top-level circle
    /// was hit; misses all prior unjudged circle-like objects (incl. slider heads).
    fn start_time_ordered_handle_hit(&mut self, obj_idx: usize, t: f64) {
        let target = self.objects[obj_idx].start_time;

        // Collect the objects to miss first (borrow-safe).
        let mut to_miss: Vec<(usize, Option<usize>)> = Vec::new();

        for &i in &self.input_order {
            let obj = &self.objects[i];
            if obj.start_time >= target {
                break;
            }

            if matches!(obj.kind, ProcKind::Circle) && !self.runtime[i].judged {
                to_miss.push((i, None));
            }

            if let ProcKind::Slider { nested, .. } = &obj.kind {
                for (n, nested_obj) in nested.iter().enumerate() {
                    if nested_obj.time >= target {
                        break;
                    }
                    if nested_obj.kind == NestedKind::Head && !self.runtime[i].nested_judged[n] {
                        to_miss.push((i, Some(n)));
                    }
                }
            }
        }

        for (i, n) in to_miss {
            let (judgement, has_windows) = self.judgement_for(i, n);
            let result = judgement.min_result();
            if let Some(n) = n {
                let label = "head";
                self.set_nested_result(i, n, result, t, judgement, has_windows, label);
            } else {
                self.runtime[i].judged = true;
                self.runtime[i].result = Some(result);
                let time_offset = t - self.objects[i].start_time;
                self.apply_score(i, None, judgement, result, t, time_offset, has_windows, "circle");
            }
        }
    }

    // ------------------------------------------------------------------
    // Object updates
    // ------------------------------------------------------------------

    fn circle_update(&mut self, obj_idx: usize, t: f64) {
        if self.runtime[obj_idx].judged {
            return;
        }

        let time_offset = t - self.objects[obj_idx].start_time;
        if !self.windows.can_be_hit(time_offset) {
            let judgement = Judgement { max_result: HitResult::Great };
            let result = judgement.min_result();
            self.runtime[obj_idx].judged = true;
            self.runtime[obj_idx].result = Some(result);
            if !self.classic_note_lock {
                self.start_time_ordered_handle_hit(obj_idx, t);
            }
            self.apply_score(obj_idx, None, judgement, result, t, time_offset, true, "circle");
        }
    }

    fn slider_update(&mut self, obj_idx: usize, t: f64) {
        // headContainer.UpdateChildrenLife() runs before DrawableSlider children update.
        if let Some(end) = self.runtime[obj_idx].slider.head_lifetime_end {
            if t >= end {
                self.runtime[obj_idx].slider.head_expired = true;
            }
        }
        // SliderInputManager.Update -> updateTracking
        self.update_tracking(obj_idx, t);
        // Nested updates in drawable container order (ticks, repeats, tail, head).
        let container_len = self.runtime[obj_idx].container_order.len();
        for k in 0..container_len {
            let nested_idx = self.runtime[obj_idx].container_order[k];
            self.try_judge_nested(obj_idx, nested_idx, t);
        }

        // DrawableSlider.CheckForResult - final slider judgement.
        let tail_idx = self.find_nested(obj_idx, NestedKind::Tail);
        let tail_judged = tail_idx.map(|ti| self.runtime[obj_idx].nested_judged[ti]).unwrap_or(true);

        if tail_judged && t >= self.objects[obj_idx].end_time && !self.runtime[obj_idx].judged {
            let (judgement, has_windows) = self.judgement_for(obj_idx, None);

            let result = if self.classic_slider_behaviour {
                // Proportional to nested hit fraction.
                let nested_len = self.runtime[obj_idx].nested_judged.len();
                let hit_ticks = self
                    .runtime[obj_idx]
                    .nested_results
                    .iter()
                    .filter(|r| r.map(|res| hit_result_ext::is_hit(res)).unwrap_or(false))
                    .count();

                if hit_ticks == nested_len {
                    HitResult::Great
                } else if hit_ticks == 0 {
                    HitResult::Miss
                } else {
                    let hit_fraction = hit_ticks as f64 / nested_len as f64;
                    if hit_fraction >= 0.5 {
                        HitResult::Ok
                    } else {
                        HitResult::Meh
                    }
                }
            } else {
                let any_hit = self.runtime[obj_idx]
                    .nested_results
                    .iter()
                    .any(|r| r.map(|res| hit_result_ext::is_hit(res)).unwrap_or(false));
                if any_hit {
                    judgement.max_result
                } else {
                    judgement.min_result()
                }
            };

            self.runtime[obj_idx].judged = true;
            self.runtime[obj_idx].result = Some(result);
            self.apply_score(obj_idx, None, judgement, result, t, 0.0, has_windows, "slider");
        }
    }

    fn try_judge_nested(&mut self, obj_idx: usize, nested_idx: usize, t: f64) {
        if self.runtime[obj_idx].nested_judged[nested_idx] {
            return;
        }

        let (nested_time, kind) = {
            let nested = nested_of(&self.objects[obj_idx]);
            (nested[nested_idx].time, nested[nested_idx].kind)
        };
        let time_offset = t - nested_time;

        match kind {
            NestedKind::Tick | NestedKind::Repeat => {
                if time_offset < 0.0 {
                    return;
                }
            }
            NestedKind::Tail => {
                if time_offset < TAIL_LENIENCY {
                    return;
                }

                // The tail can only activate after all previous ticks/repeats.
                let nested = nested_of(&self.objects[obj_idx]);
                let last_tick = nested
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, n)| matches!(n.kind, NestedKind::Tick | NestedKind::Repeat));
                if let Some((li, _)) = last_tick {
                    if !self.runtime[obj_idx].nested_judged[li] {
                        return;
                    }
                }
            }
            NestedKind::Head => {
                // Head is a circle: handle its miss below (circle-like window).
                let head_idx = nested_idx;
                if !self.windows.can_be_hit(time_offset) {
                    let (judgement, has_windows) = self.judgement_for(obj_idx, Some(head_idx));
                    let result = judgement.min_result();
                    if !self.classic_note_lock {
                        self.start_time_ordered_handle_hit(obj_idx, t);
                    }
                    self.set_nested_result(obj_idx, head_idx, result, t, judgement, has_windows, "head");
                }
                return;
            }
        }

        let head_idx = head_index_of(&self.objects[obj_idx]).unwrap();
        if !self.runtime[obj_idx].nested_judged[head_idx] {
            return;
        }

        let tracking = self.runtime[obj_idx].slider.tracking;
        if tracking {
            self.nested_hit_forcefully(obj_idx, nested_idx, t);
        } else if time_offset >= 0.0 {
            self.nested_miss_forcefully(obj_idx, nested_idx, t);
        }
    }

    fn nested_hit_forcefully(&mut self, obj_idx: usize, nested_idx: usize, t: f64) {
        self.nested_hit_forcefully_with_tick_override(obj_idx, nested_idx, t, None);
    }

    fn nested_hit_forcefully_with_tick_override(
        &mut self,
        obj_idx: usize,
        nested_idx: usize,
        t: f64,
        is_slider_tick_override: Option<bool>,
    ) {
        let (judgement, has_windows) = self.judgement_for(obj_idx, Some(nested_idx));
        let label = nested_label(&self.objects[obj_idx], nested_idx);
        self.set_nested_result_inner(
            obj_idx,
            nested_idx,
            judgement.max_result,
            t,
            judgement,
            has_windows,
            &label,
            is_slider_tick_override,
        );
    }

    fn nested_miss_forcefully(&mut self, obj_idx: usize, nested_idx: usize, t: f64) {
        let (judgement, has_windows) = self.judgement_for(obj_idx, Some(nested_idx));
        let label = nested_label(&self.objects[obj_idx], nested_idx);
        self.set_nested_result(obj_idx, nested_idx, judgement.min_result(), t, judgement, has_windows, &label);
    }

    fn spinner_update(&mut self, obj_idx: usize, t: f64) {
        let (start, end) = (self.objects[obj_idx].start_time, self.objects[obj_idx].end_time);

        // Take the spinner runtime out to avoid borrow conflicts.
        let mut rt = self.runtime[obj_idx]
            .spinner
            .take()
            .expect("spinner runtime");

        // DrawableSpinner.Update: set tracker state.
        let spinnable = start <= t && t < end;

        if self.spun_out {
            // OsuModSpunOut: HandleUserInput = false; automatic constant spin
            // at 1.01 * SpinsRequired / Duration (un-scaled by Clock.Rate).
            rt.tracking = spinnable;
            let duration = end - start;
            if rt.tracking && self.rate.abs() > 1e-7 && duration > 0.0 {
                let spins_required = match &self.objects[obj_idx].kind {
                    ProcKind::Spinner { spins_required, .. } => *spins_required,
                    _ => 0,
                };
                let elapsed_frame_time = self.prev_tick_time.map(|p| (t - p).max(0.0)).unwrap_or(0.0);
                let rate_independent_elapsed_time = elapsed_frame_time / self.rate;
                let rotation_speed = (1.01 * spins_required as f64 / duration) as f32;
                let raw_delta = ((rate_independent_elapsed_time as f32)
                    * rotation_speed
                    * std::f32::consts::PI
                    * 2.0)
                    .to_degrees();
                rt.report_delta(t, (raw_delta as f64 * self.rate.abs()) as f32);
            }
        } else {
            let any_pressed = self.pressed.contains(&Action::Left) || self.pressed.contains(&Action::Right);
            rt.tracking = spinnable && !rt.judged && any_pressed;

            // RotationTracker.Update.
            let angle = -((self.cursor.x - OBJECT_RADIUS_CENTER.0).atan2(self.cursor.y - OBJECT_RADIUS_CENTER.1))
                .to_degrees();
            let delta = match rt.last_angle {
                Some(last) => {
                    let mut d = angle - last;
                    if d > 180.0 {
                        d -= 360.0;
                    }
                    if d < -180.0 {
                        d += 360.0;
                    }
                    d
                }
                None => 0.0,
            };

            if rt.tracking && spinnable {
                // AddRotation: multiply by the true gameplay rate in f64 before narrowing.
                rt.report_delta(t, (delta as f64 * self.rate.abs()) as f32);
            }

            rt.last_angle = Some(angle);
        }

        // `SpinnerRotationTracker.Update` (end of Update): the displayed
        // angle damps toward the raw accumulated rotation with base 0.99
        // per elapsed millisecond.
        let elapsed = if rt.last_rotation_update.is_finite() {
            (t - rt.last_rotation_update).abs()
        } else {
            SIXTY_FRAME_TIME
        };
        rt.last_rotation_update = t;
        let damp_base = 0.99f64.powf(elapsed);
        rt.display_rotation = (rt.total_accumulated_rotation as f64
            + (rt.display_rotation as f64 - rt.total_accumulated_rotation as f64) * damp_base)
            as f32;

        // `DrawableSpinner.UpdateAfterChildren` -> `SpinnerSpmCalculator.
        // SetRotation(Result.TotalRotation)`, every update while
        // `Time.Current <= EndTime`. Kept in the engine so the value is
        // correct at any snapshot (and on a seek/clip start) instead of
        // only from the first rendered frame.
        if t <= end {
            let same = rt
                .spm_records
                .back()
                .is_some_and(|(lt, _)| (t - lt).abs() < 1e-3);
            if !same {
                let total = rt.total_rotation();
                if let Some(&(mut rec_t, mut rec_rot)) = rt.spm_records.front() {
                    while rt
                        .spm_records
                        .front()
                        .is_some_and(|(lt, _)| t - lt > 595.0)
                    {
                        let (lt, lr) = rt.spm_records.pop_front().unwrap();
                        rec_t = lt;
                        rec_rot = lr;
                    }
                    let dt = t - rec_t;
                    if dt > 0.0 {
                        rt.spm = ((total - rec_rot) as f64 / dt * 1000.0 * 60.0 / 360.0) as f32;
                    }
                }
                rt.spm_records.push_back((t, total));
            }
        }

        // UpdateAfterChildren: CheckForResult (final judgement at end),
        // then updateBonusScore (tick awarding per completed spin).
        if !rt.judged && t >= start && t >= end {
            // Trigger a miss result for remaining ticks.
            let tick_count = spinner_tick_count(&self.objects[obj_idx]);
            while rt.next_tick < tick_count {
                let (judgement, has_windows) = self.judgement_for(obj_idx, Some(rt.next_tick));
                let idx = rt.next_tick;
                self.apply_score(obj_idx, Some(idx), judgement, judgement.min_result(), t, 0.0, has_windows, "stick");
                rt.next_tick += 1;
            }

            let judgement = Judgement { max_result: HitResult::Great };
            let progress = spinner_progress_value(&self.objects[obj_idx], &rt);
            let result = if progress >= 1.0 {
                HitResult::Great
            } else if progress > 0.9 {
                HitResult::Ok
            } else if progress > 0.75 {
                HitResult::Meh
            } else {
                HitResult::Miss
            };

            rt.judged = true;
            rt.result = Some(result);
            self.runtime[obj_idx].judged = true;
            self.runtime[obj_idx].result = Some(result);
            self.apply_score(obj_idx, None, judgement, result, t, 0.0, false, "spinner");
        }

        // updateBonusScore
        let spins = (rt.total_rotation() / 360.0) as i32;
        if spins < rt.completed_full_spins {
            rt.completed_full_spins = spins;
        } else {
            let tick_count = spinner_tick_count(&self.objects[obj_idx]);
            while rt.completed_full_spins != spins {
                if rt.next_tick >= tick_count {
                    // Hit the spin limit - no more ticks. lazer plays
                    // `maxBonusSample` here (a sound with NO score event);
                    // emit a timeline marker so renderers can sound it too.
                    self.timeline.push(TimelineEntry {
                        time: t,
                        object_index: obj_idx,
                        label: "smax".to_string(),
                        result: HitResult::IgnoreHit,
                        combo: self.score.combo,
                        score: self.score.total_score(),
                        classic_score: self.score.classic_display_score(),
                        accuracy: self.display_accuracy(),
                        unstable_rate: self.score.unstable_rate(),
                        time_offset: 0.0,
                        cursor: self.cursor,
                    });
                    rt.completed_full_spins += 1;
                    continue;
                }

                let (judgement, has_windows) = self.judgement_for(obj_idx, Some(rt.next_tick));
                let idx = rt.next_tick;
                self.apply_score(obj_idx, Some(idx), judgement, judgement.max_result, t, 0.0, has_windows, "stick");
                rt.next_tick += 1;
                rt.completed_full_spins += 1;
            }
        }

        self.runtime[obj_idx].spinner = Some(rt);
    }

    /// osu!stable spinner physics and bonus tick emission (ported from
    /// `danser-go` `app/rulesets/osu/spinner.go`: `Spinner.processStable`).
    fn spinner_update_stable(&mut self, obj_idx: usize, t: f64) {
        let start_i = self.objects[obj_idx].start_time.trunc();
        let end_i = self.objects[obj_idx].end_time.trunc();

        let mut rt = self.runtime[obj_idx]
            .spinner
            .take()
            .expect("spinner runtime");

        if !rt.judged && t > start_i && t < end_i {
            let time_diff = match self.stable_last_frame_time {
                Some(prev) if prev != 0.0 => (t - prev).max(0.0),
                _ => SIXTY_FRAME_TIME,
            };
            let rate = if self.rate > 0.0 { self.rate } else { 1.0 };
            let max_accel_this_frame = (rt.stable_max_accel * time_diff) / rate;

            if self.spun_out || self.autopilot {
                rt.stable_current_vel = 0.03;
            } else if rt.stable_theoretical_vel > rt.stable_current_vel {
                let accel = if rt.stable_current_vel < 0.0 && self.relax {
                    max_accel_this_frame / 4.0
                } else {
                    max_accel_this_frame
                };
                rt.stable_current_vel += (rt.stable_theoretical_vel - rt.stable_current_vel).min(accel);
            } else {
                let accel = if rt.stable_current_vel > 0.0 && self.relax {
                    -max_accel_this_frame / 4.0
                } else {
                    -max_accel_this_frame
                };
                rt.stable_current_vel += (rt.stable_theoretical_vel - rt.stable_current_vel).max(accel);
            }
            rt.stable_current_vel = rt.stable_current_vel.clamp(-0.05, 0.05);

            let decay1 = 0.9f64.powf(time_diff / SIXTY_FRAME_TIME);
            rt.stable_rpm = rt.stable_rpm * decay1
                + (1.0 - decay1) * (rt.stable_current_vel.abs() * 1000.0) / (std::f64::consts::PI * 2.0) * 60.0;

            let dx = self.cursor.x as f64 - OBJECT_RADIUS_CENTER.0 as f64;
            let dy = self.cursor.y as f64 - OBJECT_RADIUS_CENTER.1 as f64;
            let mouse_angle = dy.atan2(dx);

            if !self.old_spinner_scoring && !rt.stable_updated_before {
                rt.stable_last_angle = mouse_angle;
                rt.stable_updated_before = true;
            }

            let mut angle_diff = mouse_angle - rt.stable_last_angle;
            if angle_diff < -std::f64::consts::PI {
                angle_diff += 2.0 * std::f64::consts::PI;
            } else if rt.stable_last_angle - mouse_angle < -std::f64::consts::PI {
                angle_diff = (-2.0 * std::f64::consts::PI) - rt.stable_last_angle + mouse_angle;
            }

            let decay = 0.999f64.powf(time_diff);
            rt.stable_frame_variance = decay * rt.stable_frame_variance + (1.0 - decay) * time_diff;

            if angle_diff == 0.0 {
                rt.stable_zero_count += 1;
                if rt.stable_zero_count < 2 {
                    rt.stable_theoretical_vel /= 3.0;
                } else {
                    rt.stable_theoretical_vel = 0.0;
                }
            } else {
                rt.stable_zero_count = 0;
                if !self.stable_keys.game_down_state && !self.relax {
                    angle_diff = 0.0;
                }
                if angle_diff.abs() < std::f64::consts::PI {
                    if rt.stable_frame_variance / rate > SIXTY_FRAME_TIME * 1.04 {
                        if time_diff > 0.0 {
                            rt.stable_theoretical_vel = angle_diff / (time_diff / rate);
                        } else {
                            rt.stable_theoretical_vel = 0.0;
                        }
                    } else {
                        rt.stable_theoretical_vel = angle_diff / SIXTY_FRAME_TIME;
                    }
                } else {
                    rt.stable_theoretical_vel = 0.0;
                }
            }

            rt.stable_last_angle = mouse_angle;

            let rotation_addition = rt.stable_current_vel * time_diff;
            rt.stable_rotation_count_fd += rotation_addition;
            rt.stable_rotation_count_f +=
                (((rotation_addition as f32).abs() as f64 / std::f64::consts::PI) as f32).min(1.0);
            rt.stable_rotation_count = rt.stable_rotation_count_f as i64;

            // Keep renderer snapshot fields in sync with stable physics.
            rt.tracking = rt.stable_current_vel != 0.0;
            rt.total_accumulated_rotation = (rt.stable_rotation_count_fd / rate).to_degrees() as f32;
            rt.display_rotation = rt.total_accumulated_rotation;
            rt.spm = rt.stable_rpm as f32;
            // `stable_rotation_count_f` counts half-rotations (`|delta| / PI`), so
            // 180° per unit gives full visual degrees (2.0 half-rotations = 360°).
            rt.stable_visual_total_rotation = Some(rt.stable_rotation_count_f * 180.0);

            if rt.stable_rotation_count != rt.stable_last_rotation_count {
                rt.stable_scoring_rotation_count += 1;
                let src = rt.stable_scoring_rotation_count;
                let req = rt.stable_requirement;
                if src > req + 3 && (src - (req + 3)) % 2 == 0 {
                    self.apply_score(
                        obj_idx,
                        None,
                        Judgement { max_result: HitResult::LargeBonus },
                        HitResult::LargeBonus,
                        t,
                        0.0,
                        false,
                        "stick",
                    );
                } else if src > 1 && src % 2 == 0 {
                    self.apply_score(
                        obj_idx,
                        None,
                        Judgement { max_result: HitResult::SmallBonus },
                        HitResult::SmallBonus,
                        t,
                        0.0,
                        false,
                        "stick",
                    );
                } else if src > 1 {
                    // Intermediate half-spin (`SpinnerSpin`): no score/combo/acc
                    // effect, feeds `HpSpinnerSpin` (+0.0085 * hp_mult_normal)
                    // in `build_health`.
                    self.timeline.push(TimelineEntry {
                        time: t,
                        object_index: obj_idx,
                        label: "sspin".to_string(),
                        result: HitResult::IgnoreHit,
                        combo: self.score.combo,
                        score: self.score.total_score(),
                        classic_score: self.score.classic_display_score(),
                        accuracy: self.display_accuracy(),
                        unstable_rate: self.score.unstable_rate(),
                        time_offset: 0.0,
                        cursor: self.cursor,
                    });
                }
                rt.stable_last_rotation_count = rt.stable_rotation_count;
            }
        }

        self.runtime[obj_idx].spinner = Some(rt);
    }

    /// Legacy spinner completion settlement (settles strictly after integer end time).
    fn spinner_update_post_stable(&mut self, obj_idx: usize, t: f64) {
        let end_i = self.objects[obj_idx].end_time.trunc() as i64;
        let mut rt = self.runtime[obj_idx]
            .spinner
            .take()
            .expect("spinner runtime");

        let finished = (t as i64) > end_i;
        if !rt.judged && finished {
            let req = rt.stable_requirement;
            let src = rt.stable_scoring_rotation_count;
            let (req_great, req_ok, req_meh) = if self.old_spinner_scoring {
                (req + 2, req + 1, req)
            } else {
                (req + 1, req - 1, req / 4)
            };

            let result = if (!self.old_spinner_scoring && req == 0) || src >= req_great {
                HitResult::Great
            } else if src >= req_ok {
                HitResult::Ok
            } else if src >= req_meh {
                HitResult::Meh
            } else {
                HitResult::Miss
            };

            rt.tracking = false;
            rt.judged = true;
            rt.result = Some(result);
            self.runtime[obj_idx].judged = true;
            self.runtime[obj_idx].result = Some(result);
            self.apply_score(
                obj_idx,
                None,
                Judgement { max_result: HitResult::Great },
                result,
                t,
                0.0,
                false,
                "spinner",
            );
        }

        self.runtime[obj_idx].spinner = Some(rt);
    }



    // ------------------------------------------------------------------
    // Slider tracking
    // ------------------------------------------------------------------

    fn update_tracking(&mut self, obj_idx: usize, t: f64) {
        let was_tracking = self.runtime[obj_idx].slider.tracking;
        let valid_position = self.is_mouse_in_follow_area(obj_idx, t, was_tracking);
        self.update_tracking_with(obj_idx, t, valid_position);
    }

    fn update_tracking_with(&mut self, obj_idx: usize, t: f64, valid_position: bool) {
        let was_tracking = self.runtime[obj_idx].slider.tracking;
        let head_hit_action = self.runtime[obj_idx].slider.head_hit_action;

        if head_hit_action.is_none() {
            self.runtime[obj_idx].slider.time_to_accept_any_key_after = None;
        }

        if let Some(head_action) = head_hit_action {
            if self.runtime[obj_idx].slider.time_to_accept_any_key_after.is_none() {
                let other = if head_action == Action::Right { Action::Left } else { Action::Right };
                if self.runtime[obj_idx].slider.last_pressed_mask & action_bit(other) == 0 {
                    self.runtime[obj_idx].slider.time_to_accept_any_key_after = Some(t);
                }
            }
        }

        let mut valid_tracking_action = false;
        let mut new_last_mask = 0u8;
        for &action in &self.pressed {
            if self.is_valid_tracking_action(obj_idx, t, action, head_hit_action) {
                valid_tracking_action = true;
            }
            new_last_mask |= action_bit(action);
        }
        self.runtime[obj_idx].slider.last_pressed_mask = new_last_mask;

        let all_judged = self.slider_all_judged(obj_idx);
        let end_time = self.objects[obj_idx].end_time;
        let new_tracking =
            (!all_judged || t <= end_time) && valid_position && valid_tracking_action;
        if new_tracking != was_tracking && !self.runtime[obj_idx].judged {
            self.runtime[obj_idx].slider.tracking_events.push((t, new_tracking));
        }
        self.runtime[obj_idx].slider.tracking = new_tracking;
    }

    fn is_valid_tracking_action(&self, obj_idx: usize, t: f64, action: Action, hit_action: Option<Action>) -> bool {
        if let Some(hit_action) = hit_action {
            let accept_any_after = self.runtime[obj_idx].slider.time_to_accept_any_key_after;
            if accept_any_after.is_none() || t <= accept_any_after.unwrap() {
                return action == hit_action;
            }
        }
        matches!(action, Action::Left | Action::Right)
    }

    fn is_mouse_in_follow_area(&self, obj_idx: usize, t: f64, expanded: bool) -> bool {
        let obj = &self.objects[obj_idx];
        let path_progress_pos = match &obj.kind {
            ProcKind::Slider { duration, .. } => {
                let follow_progress = ((t - obj.start_time) / duration).clamp(0.0, 1.0);
                path_position_at(obj, follow_progress)
            }
            _ => return false,
        };

        let radius = if expanded {
            obj.radius * FOLLOW_AREA
        } else {
            obj.radius
        };

        let mouse_position_in_slider = self.cursor - obj.stacked_position();
        (mouse_position_in_slider - path_progress_pos).length_squared() <= radius * radius
    }

    // ------------------------------------------------------------------
    // Automation mods (Relax / Autopilot)
    // ------------------------------------------------------------------

    /// Port of `OsuModRelax.Update(Playfield)` for legacy replays without embedded presses.
    fn update_relax(&mut self, t: f64) {
        let mut requires_hold = false;
        let mut requires_hit = false;

        let alive = self.alive_top_level(t);
        for obj_idx in alive {
            let obj = &self.objects[obj_idx];
            if t < obj.start_time - RELAX_LENIENCY {
                break;
            }

            let is_hit = self.runtime[obj_idx].result.is_some_and(hit_result_ext::is_hit);
            let has_ended = !obj.is_circle() && t > obj.end_time;
            if is_hit || has_ended {
                continue;
            }

            match &obj.kind {
                ProcKind::Circle => {
                    if self.relax_handle_hit_circle(obj_idx, false, t) {
                        requires_hit = true;
                    }
                }
                ProcKind::Slider { .. } => {
                    let head_hit = head_index_of(obj)
                        .and_then(|hi| self.runtime[obj_idx].nested_results[hi])
                        .is_some_and(hit_result_ext::is_hit);
                    if !head_hit && self.relax_handle_hit_circle(obj_idx, true, t) {
                        requires_hit = true;
                    }
                    let tracking = self.runtime[obj_idx].slider.tracking;
                    requires_hold |= self.relax_perfect_timing
                        || self.is_mouse_in_follow_area(obj_idx, t, tracking);
                }
                ProcKind::Spinner { spins_required, .. } => {
                    requires_hold |= *spins_required > 0;
                }
            }
        }

        if requires_hit {
            self.relax_change_state(false, t);
            self.relax_change_state(true, t);
        }

        if requires_hold {
            self.relax_change_state(true, t);
        } else if self.relax_state.is_down_state
            && t - self.relax_state.last_state_change_time > crate::auto::KEY_UP_DELAY
        {
            self.relax_change_state(false, t);
        }

        self.relax_state.last_process_time = t;
    }

    fn relax_handle_hit_circle(&self, obj_idx: usize, is_head: bool, t: f64) -> bool {
        let start = if is_head {
            head_start(&self.objects[obj_idx])
        } else {
            self.objects[obj_idx].start_time
        };
        if self.relax_perfect_timing {
            self.relax_state.last_process_time < start && t >= start
        } else {
            let obj = &self.objects[obj_idx];
            if is_head && self.runtime[obj_idx].slider.head_expired {
                return false;
            }
            let hovered = Vec2::distance(self.cursor, obj.stacked_position()) <= obj.radius;
            hovered && self.windows.can_be_hit(t - start)
        }
    }

    fn relax_change_state(&mut self, down: bool, t: f64) {
        if self.relax_state.is_down_state == down {
            return;
        }
        self.relax_state.is_down_state = down;
        self.relax_state.last_state_change_time = t;

        if down {
            let action = if self.relax_state.was_left {
                Action::Left
            } else {
                Action::Right
            };
            self.relax_state.was_left = !self.relax_state.was_left;
            if !self.pressed.contains(&action) {
                self.pressed.push(action);
            }
            self.dispatch_press(t, action);
        } else {
            // LegacyReplayPressHandler.HandleRelease
            let action = if self.relax_state.was_left {
                Action::Right
            } else {
                Action::Left
            };
            self.pressed.retain(|a| *a != action);
        }
    }

    /// Port of `OsuModAutopilot.Update(Playfield)`.
    fn update_autopilot(&mut self, t: f64) {
        if self.autopilot_frames.is_empty() {
            return;
        }
        let last_idx = self.autopilot_frames.len() as isize - 1;
        if self.autopilot_frame >= last_idx {
            return;
        }

        let next_idx = (self.autopilot_frame + 1) as usize;
        let advance = if self.autopilot_frame < 0 {
            true
        } else {
            let cur_idx = self.autopilot_frame as usize;
            (self.autopilot_frames[next_idx].time - t).abs()
                <= (self.autopilot_frames[cur_idx].time - t).abs()
        };

        if advance {
            self.autopilot_frame += 1;
            let pos = self.autopilot_frames[self.autopilot_frame as usize].position;
            self.cursor = Vec2::new(pos.0, pos.1);
        }
    }

    // ------------------------------------------------------------------
    // Helpers
    // ------------------------------------------------------------------

    fn slider_all_judged(&self, obj_idx: usize) -> bool {
        self.runtime[obj_idx].judged && self.runtime[obj_idx].nested_judged.iter().all(|&j| j)
    }

    fn slider_head_judged(&self, obj_idx: usize) -> bool {
        head_index_of(&self.objects[obj_idx])
            .is_some_and(|hi| self.runtime[obj_idx].nested_judged[hi])
    }

    fn is_object_done(&self, obj_idx: usize, t: f64) -> bool {
        match &self.objects[obj_idx].kind {
            ProcKind::Circle => self.runtime[obj_idx].judged,
            ProcKind::Slider { .. } => {
                self.slider_all_judged(obj_idx)
                    && t > self.objects[obj_idx].end_time
                    && !self.runtime[obj_idx].slider.tracking
                    && (!self.classic_note_lock || self.runtime[obj_idx].slider.head_expired)
            }
            ProcKind::Spinner { .. } => {
                // Keep spinners active through `end_time + MISS_WINDOW` so visual
                // snapshots receive exact damped `display_rotation`.
                self.runtime[obj_idx].judged && t > self.objects[obj_idx].end_time + MISS_WINDOW
            }
        }
    }

    fn has_active_slider(&self, window_end: f64) -> bool {
        if self.active_sliders.iter().any(|&idx| {
            !self.slider_all_judged(idx)
                && (self.objects[idx].start_time <= window_end || self.slider_head_judged(idx))
        }) {
            return true;
        }
        if self.next_spawn < self.spawn_order.len() {
            for &idx in &self.spawn_order[self.next_spawn..] {
                let obj = &self.objects[idx];
                if obj.start_time - obj.time_preempt > window_end {
                    break;
                }
                if obj.is_slider() && obj.start_time <= window_end {
                    return true;
                }
            }
        }
        false
    }

    fn next_active_slider_event_time(&self, after: f64, limit: f64) -> Option<f64> {
        let mut best: Option<f64> = None;
        let mut consider = |cand: f64| {
            if cand > after && cand < limit && best.is_none_or(|b| cand < b) {
                best = Some(cand);
            }
        };

        for &idx in &self.active_sliders {
            if self.slider_all_judged(idx) {
                continue;
            }
            let obj = &self.objects[idx];
            for (n_idx, n) in nested_of(obj).iter().enumerate() {
                if self.runtime[idx].nested_judged[n_idx] {
                    continue;
                }
                match n.kind {
                    NestedKind::Tick | NestedKind::Repeat => consider(n.time),
                    NestedKind::Tail => {
                        let mut tail_open = n.time + TAIL_LENIENCY;
                        while tail_open - n.time < TAIL_LENIENCY {
                            tail_open = tail_open.next_up();
                        }
                        consider(tail_open);
                        consider(n.time);
                    }
                    NestedKind::Head => {}
                }
            }
            if !self.runtime[idx].judged {
                consider(obj.end_time);
            }
        }

        best
    }

    fn top_level_all_judged(&self, obj_idx: usize) -> bool {
        match &self.objects[obj_idx].kind {
            ProcKind::Slider { .. } => self.slider_all_judged(obj_idx),
            _ => self.runtime[obj_idx].judged,
        }
    }

    fn nested_is_judged(&self, obj_idx: usize, nested_idx: usize) -> bool {
        self.runtime[obj_idx].nested_judged[nested_idx]
    }

    fn find_nested(&self, obj_idx: usize, kind: NestedKind) -> Option<usize> {
        nested_of(&self.objects[obj_idx])
            .iter()
            .position(|n| n.kind == kind)
    }

    fn set_nested_result(
        &mut self,
        obj_idx: usize,
        nested_idx: usize,
        result: HitResult,
        t: f64,
        judgement: Judgement,
        has_windows: bool,
        label: &str,
    ) {
        self.set_nested_result_inner(obj_idx, nested_idx, result, t, judgement, has_windows, label, None);
    }

    #[allow(clippy::too_many_arguments)]
    fn set_nested_result_inner(
        &mut self,
        obj_idx: usize,
        nested_idx: usize,
        result: HitResult,
        t: f64,
        judgement: Judgement,
        has_windows: bool,
        label: &str,
        is_slider_tick_override: Option<bool>,
    ) {
        self.runtime[obj_idx].nested_judged[nested_idx] = true;
        self.runtime[obj_idx].nested_results[nested_idx] = Some(result);
        let (nested_time, is_head) = {
            let n = &nested_of(&self.objects[obj_idx])[nested_idx];
            (n.time, n.kind == NestedKind::Head)
        };
        if is_head {
            let max_offset = if has_windows { MISS_WINDOW } else { 0.0 };
            let time_absolute = nested_time + (t - nested_time).min(max_offset);
            // DrawableHitCircle.UpdateHitStateTransforms:
            //   Hit  -> Delay(800).FadeOut() + Expire() => LifetimeEnd = time_absolute + 801
            //   Miss -> FadeOut(100) + Expire()         => LifetimeEnd = time_absolute + 101
            let lifetime_offset = if hit_result_ext::is_hit(result) { 801.0 } else { 101.0 };
            self.runtime[obj_idx].slider.head_lifetime_end = Some(time_absolute + lifetime_offset);
        }
        let time_offset = t - nested_time;
        self.apply_score_inner(
            obj_idx,
            Some(nested_idx),
            judgement,
            result,
            t,
            time_offset,
            has_windows,
            label,
            is_slider_tick_override,
        );
    }

    fn apply_score(
        &mut self,
        obj_idx: usize,
        nested_idx: Option<usize>,
        judgement: Judgement,
        result: HitResult,
        t: f64,
        time_offset: f64,
        has_windows: bool,
        label: &str,
    ) {
        self.apply_score_inner(obj_idx, nested_idx, judgement, result, t, time_offset, has_windows, label, None);
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_score_inner(
        &mut self,
        obj_idx: usize,
        nested_idx: Option<usize>,
        judgement: Judgement,
        result: HitResult,
        t: f64,
        time_offset: f64,
        has_windows: bool,
        label: &str,
        is_slider_tick_override: Option<bool>,
    ) {
        // TimeOffset for hit events: min(raw - end, MaximumJudgementOffset).
        let end_time = match nested_idx {
            None => self.objects[obj_idx].end_time,
            Some(n) => match &self.objects[obj_idx].kind {
                ProcKind::Slider { nested, .. } => nested[n].time,
                ProcKind::Spinner { ticks, .. } => ticks[n],
                ProcKind::Circle => self.objects[obj_idx].end_time,
            },
        };
        let max_judgement_offset = if has_windows { MISS_WINDOW } else { 0.0 };
        let event_offset = (t - end_time).min(max_judgement_offset);

        let combo_override = self.classic_combo_override(obj_idx, nested_idx, result);
        let is_slider_tick = is_slider_tick_override.unwrap_or_else(|| label.starts_with("tick"));
        self.score.apply_result_detailed(
            judgement,
            result,
            t,
            event_offset,
            has_windows,
            self.rate,
            combo_override,
            is_slider_tick,
        );

        // `JudgementResult.TimeAbsolute`: min(RawTime, GetEndTime() +
        // MaximumJudgementOffset). `event_offset` is already that clamped
        // delta, so end + event_offset reproduces lazer's recorded
        // timestamp (late frame-evaluated results stamp at the clamp).
        // Spinner ticks are exempt: their MaximumJudgementOffset is the
        // whole spinner duration (the clamp never binds there), and they
        // fire at the actual full-rotation moment, not the grid.
        let entry = TimelineEntry {
            time: if label == "stick" || label == "smax" { t } else { end_time + event_offset },
            object_index: obj_idx,
            label: label.to_string(),
            result,
            combo: self.score.combo,
            score: self.score.total_score(),
            classic_score: self.score.classic_display_score(),
            accuracy: self.display_accuracy(),
            unstable_rate: self.score.unstable_rate(),
            time_offset,
            cursor: self.cursor,
        };
        self.timeline.push(entry);
    }

    /// `HealthProcessor` pass. Two processor variants by mode, exactly as
    /// lazer picks them:
    ///
    /// - **default** (`OsuHealthProcessor`): binary-search drain rate over
    ///   a perfect-play increase list, per-result table, combo-end bonus.
    /// - **`ModClassic` "Classic health" (default on)** (`OsuLegacyHealthProcessor`
    ///   → `LegacyDrainingHealthProcessor`): the stable-style iterative
    ///   `testDrop` solver, increases scaled by the solved
    ///   `HpMultiplierNormal`, and NO combo-end bonus.
    /// Build sorted, merged, finite `[p0, p1]` no-drain intervals from
    /// `self.breaks`, discarding breaks that fall entirely before the first
    /// hit object or after the last hit object so `-inf`/`+inf` never leak
    /// into `HealthInfo::no_drain` or downstream consumers.
    ///
    /// When `drain_until_break_start` is true (osu!stable pre-v8 beatmaps),
    /// each valid break starts at `b0` instead of the preceding object's end
    /// so `[prev_obj.end, break.start]` continues draining.
    fn build_no_drain(&self, trunc_times: bool, drain_until_break_start: bool) -> Vec<(f64, f64)> {
        let first_obj_start = self
            .objects
            .first()
            .map(|o| if trunc_times { o.start_time.trunc() } else { o.start_time })
            .unwrap_or(f64::NEG_INFINITY);
        let obj_end = |i: usize, o: &ProcObject| -> f64 {
            if trunc_times {
                if self.classic_slider_behaviour && matches!(o.kind, ProcKind::Slider { .. }) {
                    self.runtime[i].slider.stable_end_time
                } else {
                    o.end_time.trunc()
                }
            } else {
                o.end_time
            }
        };
        let mut raw: Vec<(f64, f64)> = Vec::new();
        for &(raw_b0, raw_b1) in &self.breaks {
            let (b0, b1) = if trunc_times {
                (raw_b0.trunc(), raw_b1.trunc())
            } else {
                (raw_b0, raw_b1)
            };
            if trunc_times {
                let too_short = if self.old_stable_2015 {
                    b1 - b0 <= 650.0
                } else {
                    b1 - b0 < 650.0
                };
                if too_short || b0 <= first_obj_start {
                    continue;
                }
                // Ignore malformed breaks spanning an intermediate hit object start.
                let overlaps_obj = self.objects.iter().any(|o| {
                    let st = o.start_time.trunc();
                    st > b0 && st < b1
                });
                if overlaps_obj {
                    continue;
                }
            }
            let prev_end = self
                .objects
                .iter()
                .enumerate()
                .map(|(i, o)| obj_end(i, o))
                .filter(|&t| t <= b0)
                .fold(f64::NEG_INFINITY, f64::max);
            let p0 = if drain_until_break_start {
                if prev_end.is_finite() {
                    b0
                } else {
                    f64::NEG_INFINITY
                }
            } else {
                prev_end
            };
            let p1 = self
                .objects
                .iter()
                .map(|o| if trunc_times { o.start_time.trunc() } else { o.start_time })
                .filter(|&t| t >= b1)
                .fold(f64::INFINITY, f64::min);
            if p0.is_finite() && p1.is_finite() && p1 > p0 {
                raw.push((p0, p1));
            }
        }
        raw.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        let mut merged: Vec<(f64, f64)> = Vec::with_capacity(raw.len());
        for (p0, p1) in raw {
            if let Some(last) = merged.last_mut() {
                if p0 <= last.1 {
                    last.1 = last.1.max(p1);
                    continue;
                }
            }
            merged.push((p0, p1));
        }
        merged
    }

    fn build_health(&self) -> crate::health::HealthInfo {
        use crate::health as h;

        if self.is_legacy_replay && self.classic_health {
            let drain_start = self
                .objects
                .first()
                .map(|o| o.start_time.trunc() - o.time_preempt.trunc())
                .unwrap_or(0.0);
            let drain_end = self
                .objects
                .last()
                .map(|o| {
                    let last_i = self.objects.len() - 1;
                    if self.classic_slider_behaviour && matches!(o.kind, ProcKind::Slider { .. }) {
                        self.runtime[last_i].slider.stable_end_time
                    } else {
                        o.end_time.trunc()
                    }
                })
                .unwrap_or(0.0);

            let no_drain = self.build_no_drain(true, self.beatmap_version < 8);

            let spinner_ratio = h::difficulty_range(self.stable_od, 3.0, 5.0, 7.5);
            let mut objs: Vec<h::StableHealthObject> = Vec::with_capacity(self.objects.len());
            let mut spinner_ranges: Vec<(f64, f64)> = Vec::new();
            let mut combo_end_flags: Vec<bool> = Vec::with_capacity(self.objects.len());

            for (i, obj) in self.objects.iter().enumerate() {
                let is_combo_end =
                    (i + 1 == self.objects.len()) || self.effective_new_combo.get(i + 1).copied().unwrap_or(false);
                combo_end_flags.push(is_combo_end);

                let start = obj.start_time.trunc();
                let end = if self.classic_slider_behaviour && matches!(obj.kind, ProcKind::Slider { .. }) {
                    self.runtime[i].slider.stable_end_time
                } else {
                    obj.end_time.trunc()
                };
                let (slider_repeats, slider_ticks, spinner_spins) = match &obj.kind {
                    ProcKind::Slider { nested, span_count, .. } => {
                        let ticks = nested.iter().filter(|n| n.kind == NestedKind::Tick).count();
                        (span_count + 1, ticks, 0)
                    }
                    ProcKind::Spinner { .. } => {
                        if !self.old_spinner_scoring {
                            spinner_ranges.push((start, end));
                        }
                        let spins = if self.old_spinner_scoring {
                            (((end - start) as f32 / 1000.0f32) as f64 * spinner_ratio).max(0.0) as usize
                        } else {
                            (((end - start) / 1000.0) * spinner_ratio).max(0.0) as usize
                        };
                        (0, 0, spins)
                    }
                    ProcKind::Circle => (0, 0, 0),
                };

                objs.push(h::StableHealthObject {
                    start,
                    end,
                    slider_repeats,
                    slider_ticks,
                    spinner_spins,
                    is_combo_end,
                });
            }

            let (passive_drain, hp_mult_normal, hp_mult_combo_end) =
                h::compute_drain_rate_stable_for_era(
                    &objs,
                    drain_start,
                    &self.breaks,
                    self.hp_drain,
                    self.beatmap_version,
                    self.old_stable_2015,
                    !self.old_spinner_scoring,
                );
            let drain_rate = if self.half_time {
                passive_drain * 0.75
            } else {
                passive_drain
            };

            let mut info = crate::health::HealthInfo {
                drain_rate,
                drain_start,
                drain_end,
                no_drain,
                spinner_ranges,
                ..Default::default()
            };

            let mut events: Vec<(f64, f64)> = Vec::with_capacity(self.timeline.len());
            let mut hp = 1.0f64;
            let mut prev_t = drain_start;
            let mut failed = false;
            // `danser-go` `ruleset.go`: NoFail (and Relax/Autopilot on stable)
            // short-circuit fail handling before EZ extra lives are consulted.
            let cannot_fail = self.no_fail || self.relax || self.autopilot;
            let mut recoveries: u8 =
                if self.easy && !cannot_fail && !self.sudden_death && !self.perfect {
                    2
                } else {
                    0
                };
            let mut current_katu = 0u32;
            let mut current_bad = 0u32;
            let mut judged_top = vec![false; self.objects.len()];
            let first_obj_start = self
                .objects
                .first()
                .map(|o| o.start_time.trunc())
                .unwrap_or(f64::NEG_INFINITY);

            for e in &self.timeline {
                let ev_t = e.time.max(prev_t);
                hp = (hp - info.drain_rate * h::drain_span(&info, prev_t, ev_t)).max(0.0);
                prev_t = ev_t;

                let is_tick = e.label.starts_with("tick");
                let is_spinner_spin = e.label == "sspin";
                let mut amount = h::increase_for_stable(
                    e.result,
                    is_tick,
                    is_spinner_spin,
                    self.hp_drain,
                    hp_mult_normal,
                );

                // `danser-go` `OsuRuleSet.processGekiKatu` + combo-end HP bonus.
                let is_top_level = matches!(e.label.as_str(), "circle" | "slider" | "spinner");
                if is_top_level {
                    match e.result {
                        HitResult::Ok => current_katu += 1,
                        HitResult::Meh | HitResult::Miss => current_bad += 1,
                        _ => {}
                    }
                    if e.object_index < judged_top.len() {
                        judged_top[e.object_index] = true;
                    }
                    if combo_end_flags.get(e.object_index).copied().unwrap_or(false) {
                        let mut all_clicked = true;
                        let mut k = e.object_index;
                        while k > 0 {
                            if self.effective_new_combo.get(k).copied().unwrap_or(false) {
                                break;
                            }
                            k -= 1;
                            if !judged_top[k] {
                                all_clicked = false;
                                break;
                            }
                        }
                        if hit_result_ext::is_hit(e.result) {
                            let bonus = if current_katu == 0 && current_bad == 0 && all_clicked {
                                0.07 // GekiAddition = 14 / 200
                            } else if current_bad == 0 && all_clicked {
                                0.05 // KatuAddition = 10 / 200
                            } else {
                                0.03 // MuAddition = 6 / 200
                            };
                            amount += hp_mult_combo_end * bonus;
                        }
                        current_katu = 0;
                        current_bad = 0;
                    }
                }

                hp = (hp + amount).clamp(0.0, 1.0);
                let is_bonus_judgement = e.label == "stick" || is_spinner_spin || h::is_bonus(e.result);
                if !cannot_fail
                    && ev_t > first_obj_start
                    && hp <= 1e-7
                    && !is_bonus_judgement
                    && e.result != HitResult::IgnoreHit
                {
                    if recoveries > 0 {
                        recoveries -= 1;
                        hp = (hp + 0.8).clamp(0.0, 1.0);
                    } else {
                        failed = true;
                    }
                }
                events.push((ev_t, hp));
            }

            info.events = events;
            info.failed = failed;
            return info;
        }

        let drain_start = self.objects.first().map(|o| o.start_time).unwrap_or(0.0);
        let drain_end = self.objects.last().map(|o| o.end_time).unwrap_or(0.0);

        // No-drain periods: `PeriodTracker` over `beatmap.Breaks` - each
        // break widens to the surrounding object gap
        // (`[last object end <= break.start, first object start >= break.end]`).
        let no_drain = self.build_no_drain(false, false);

        let mut info = crate::health::HealthInfo {
            drain_start,
            drain_end,
            no_drain,
            ..Default::default()
        };

        let (drain_rate, hp_multiplier) = if self.classic_health {
            // `OsuLegacyHealthProcessor`: top-level object walk with nested
            // max-result increases (spinner bonus ticks excluded from the
            // enumeration).
            let mut objs: Vec<h::LegacyObject> = Vec::with_capacity(self.objects.len());
            for obj in &self.objects {
                let mut legacy = h::LegacyObject {
                    start: obj.start_time,
                    end: obj.end_time,
                    nested: Vec::new(),
                    own: 0.0,
                };
                match &obj.kind {
                    ProcKind::Slider { nested, .. } => {
                        for n in nested {
                            let (r, tick) = match n.kind {
                                NestedKind::Head => (
                                    if self.classic_slider_behaviour { HitResult::LargeTickHit } else { HitResult::Great },
                                    false,
                                ),
                                NestedKind::Tick => (HitResult::LargeTickHit, true),
                                NestedKind::Repeat => (HitResult::LargeTickHit, false),
                                NestedKind::Tail => (
                                    if self.classic_slider_behaviour { HitResult::SmallTickHit } else { HitResult::SliderTailHit },
                                    false,
                                ),
                            };
                            legacy.nested.push(h::increase_for(r, tick, self.hp_drain));
                        }
                        legacy.own = if self.classic_slider_behaviour {
                            h::increase_for(HitResult::Great, false, self.hp_drain)
                        } else {
                            0.0
                        };
                    }
                    ProcKind::Spinner { ticks, spins_required, .. } => {
                        // Nested spinner ticks except SpinnerBonusTick
                        // (the judge's tick model: the first
                        // spins_required+2 ticks are SmallBonus, beyond
                        // that LargeBonus).
                        for (n, _) in ticks.iter().enumerate() {
                            if n >= spins_required + 2 {
                                continue;
                            }
                            legacy
                                .nested
                                .push(h::increase_for(HitResult::SmallBonus, false, self.hp_drain));
                        }
                        legacy.own = h::increase_for(HitResult::Great, false, self.hp_drain);
                    }
                    ProcKind::Circle => {
                        legacy.own = h::increase_for(HitResult::Great, false, self.hp_drain);
                    }
                }
                objs.push(legacy);
            }
            h::compute_drain_rate_legacy(&objs, drain_start, &self.breaks, self.hp_drain)
        } else {
            // `OsuHealthProcessor`: perfect-play increase list (nested
            // first, then the object itself, max results, bonus results
            // excluded from the collection).
            let mut sim: Vec<(f64, f64)> = Vec::new();
            for (i, obj) in self.objects.iter().enumerate() {
                match &obj.kind {
                    ProcKind::Slider { nested, .. } => {
                        for n in nested {
                            let result = match n.kind {
                                NestedKind::Head => {
                                    if self.classic_slider_behaviour { HitResult::LargeTickHit } else { HitResult::Great }
                                }
                                NestedKind::Tick | NestedKind::Repeat => HitResult::LargeTickHit,
                                NestedKind::Tail => {
                                    if self.classic_slider_behaviour { HitResult::SmallTickHit } else { HitResult::SliderTailHit }
                                }
                            };
                            let is_tick = n.kind == NestedKind::Tick;
                            if !h::is_bonus(result) {
                                sim.push((n.time, h::increase_for(result, is_tick, self.hp_drain)));
                            }
                        }
                        // The slider's own (body) judgement closes the object.
                        let (judgement, _) = self.judgement_for(i, None);
                        if !h::is_bonus(judgement.max_result) {
                            sim.push((obj.end_time, h::increase_for(judgement.max_result, false, self.hp_drain)));
                        }
                    }
                    ProcKind::Spinner { .. } => {
                        // Spinner bonus ticks are bonus results (excluded from
                        // the solver collection); the spinner itself is judged
                        // Great at its end.
                        sim.push((obj.end_time, h::increase_for(HitResult::Great, false, self.hp_drain)));
                    }
                    ProcKind::Circle => {
                        sim.push((obj.start_time, h::increase_for(HitResult::Great, false, self.hp_drain)));
                    }
                }
            }
            let rate = h::compute_drain_rate(
                &sim,
                drain_start,
                &self.breaks,
                h::target_minimum_health(self.hp_drain),
            );
            (rate, 1.0)
        };

        info.drain_rate = drain_rate;

        // Live playthrough: drain integrates between judgements (clamped
        // at 0 like the health bindable), then each increase applies
        // through the processor's table. The default processor layers the
        // running `ComboResult` degradation and the top-level
        // (`LastInCombo`) combo-end bonus on top; the legacy (classic)
        // processor has neither and scales every increase by the solved
        // `HpMultiplierNormal` instead.
        let mut events: Vec<(f64, f64)> = Vec::with_capacity(self.timeline.len());
        let mut hp = 1.0f64;
        let mut prev_t = drain_start;
        let mut combo_result = 2u8; // ComboResult: None=0 < Good=1 < Perfect=2
        let mut failed = false;
        // `Player.CheckModsAllowFailure`: `ModNoFail.PerformFail()` returns false
        // and short-circuits `ModEasyWithExtraLives.PerformFail()`.
        let cannot_fail = self.no_fail;
        let mut recoveries: u8 =
            if self.easy && !cannot_fail && !self.sudden_death && !self.perfect {
                2
            } else {
                0
            };

        for e in &self.timeline {
            let ev_t = e.time.max(prev_t);
            hp = (hp - info.drain_rate * h::drain_span(&info, prev_t, ev_t)).max(0.0);
            prev_t = ev_t;

            let is_tick = e.label.starts_with("tick");
            let base_amount = h::increase_for(e.result, is_tick, self.hp_drain);
            // `OsuLegacyHealthProcessor.GetHealthIncreaseFor`: misses return
            // early WITHOUT multiplying by `HpMultiplierNormal`; only positive
            // gains scale with `hp_multiplier`.
            let mut amount = if base_amount > 0.0 {
                base_amount * hp_multiplier
            } else {
                base_amount
            };

            if !self.classic_health && e.label != "smax" {
                let is_top_level = matches!(e.label.as_str(), "circle" | "slider" | "spinner");
                if is_top_level && self.effective_new_combo.get(e.object_index).copied().unwrap_or(false) {
                    combo_result = 2;
                }
                match e.result {
                    HitResult::LargeTickMiss | HitResult::Ok => combo_result = combo_result.min(1),
                    HitResult::Meh | HitResult::Miss => combo_result = combo_result.min(0),
                    _ => {}
                }
                // The slider-tail miss is a special judgement that degrades
                // to Good.
                if e.label == "tail" && !hit_result_ext::is_hit(e.result) {
                    combo_result = combo_result.min(1);
                }
                // `combo.LastInCombo` is only ever set on TOP-LEVEL objects
                // (`UpdateComboInformation` marks the previous top-level
                // object; nested slider pieces keep the default false), so
                // the bonus fires on circle/slider-body/spinner judgements
                // only.
                if is_top_level
                    && self.last_in_combo.get(e.object_index).copied().unwrap_or(false)
                    && hit_result_ext::is_hit(e.result)
                {
                    amount += match combo_result {
                        2 => 0.07,
                        1 => 0.05,
                        _ => 0.03,
                    };
                }
            }

            hp = (hp + amount).clamp(0.0, 1.0);

            // `CheckDefaultFailCondition` (bonus-max judgements and IgnoreHit exempt;
            // `Precision.AlmostBigger(0, hp)` uses 1e-7 tolerance).
            let is_bonus_judgement = e.label == "stick" || h::is_bonus(e.result);
            if !cannot_fail
                && hp <= 1e-7
                && !is_bonus_judgement
                && e.result != HitResult::IgnoreHit
            {
                if recoveries > 0 {
                    recoveries -= 1;
                    // `ModEasyWithExtraLives.PerformFail`: `health.Value = health.MaxValue`.
                    hp = 1.0;
                } else {
                    failed = true;
                }
            }

            events.push((ev_t, hp));
        }

        info.events = events;
        info.failed = failed;
        info
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ClickAction {
    Ignore,
    Shake,
    Hit,
}

fn head_index_of(obj: &ProcObject) -> Option<usize> {
    match &obj.kind {
        ProcKind::Slider { nested, .. } => nested.iter().position(|n| n.kind == NestedKind::Head),
        _ => None,
    }
}

fn head_start(obj: &ProcObject) -> f64 {
    head_index_of(obj)
        .and_then(|i| nested_of(obj).get(i).map(|n| n.time))
        .unwrap_or(obj.start_time)
}

fn nested_of(obj: &ProcObject) -> &[crate::process::NestedObj] {
    match &obj.kind {
        ProcKind::Slider { nested, .. } => nested,
        _ => &[],
    }
}

fn effective_stable_tick_distance(
    proc_tick_distance: f64,
    beatmap_version: i32,
    slider_multiplier: f64,
    slider_tick_rate: f64,
) -> f64 {
    if !proc_tick_distance.is_finite() {
        f64::INFINITY
    } else if beatmap_version < 8 {
        100.0 * slider_multiplier / slider_tick_rate
    } else {
        proc_tick_distance
    }
}

fn stable_nested_point_time(
    obj: &ProcObject,
    nested: &crate::process::NestedObj,
    slider: &SliderRuntime,
) -> f64 {
    match nested.kind {
        NestedKind::Tail => {
            let start_i = obj.start_time.trunc() as i64;
            let end_i = slider.stable_end_time as i64;
            let tail_end_i = slider.stable_tail_end_time as i64;
            (start_i + (end_i - start_i) / 2).max(tail_end_i - 36) as f64
        }
        NestedKind::Repeat => slider
            .stable_repeat_times
            .get(nested.span_index)
            .copied()
            .unwrap_or_else(|| nested.time.trunc()),
        NestedKind::Tick => {
            if !slider.stable_tick_times.is_empty() {
                let all_nested = nested_of(obj);
                let total_ticks = all_nested
                    .iter()
                    .filter(|n| n.kind == NestedKind::Tick)
                    .count();
                if slider.stable_tick_times.len() == total_ticks {
                    let tick_ord = all_nested
                        .iter()
                        .filter(|n| n.kind == NestedKind::Tick)
                        .position(|n| std::ptr::eq(n, nested));
                    if let Some(ord) = tick_ord {
                        return slider.stable_tick_times[ord];
                    }
                } else {
                    let fallback = nested.time.trunc();
                    if let Some(&closest) = slider
                        .stable_tick_times
                        .iter()
                        .min_by(|a, b| (**a - fallback).abs().total_cmp(&(**b - fallback).abs()))
                    {
                        if (closest - fallback).abs() <= 5.0 {
                            return closest;
                        }
                    }
                }
            }
            nested.time.trunc()
        }
        NestedKind::Head => obj.start_time.trunc(),
    }
}

fn nested_label(obj: &ProcObject, nested_idx: usize) -> String {
    let nested = nested_of(obj);
    match nested[nested_idx].kind {
        NestedKind::Head => "head".to_string(),
        NestedKind::Tail => "tail".to_string(),
        NestedKind::Tick => format!("tick{}", nested_idx),
        NestedKind::Repeat => format!("repeat{}", nested_idx),
    }
}

fn spinner_progress_value(obj: &ProcObject, rt: &SpinnerRuntime) -> f32 {
    match &obj.kind {
        ProcKind::Spinner { spins_required, .. } => {
            if *spins_required == 0 {
                1.0
            } else {
                (rt.total_rotation() / 360.0 / *spins_required as f32).clamp(0.0, 1.0)
            }
        }
        _ => unreachable!(),
    }
}

fn spinner_tick_count(obj: &ProcObject) -> usize {
    match &obj.kind {
        ProcKind::Spinner { ticks, .. } => ticks.len(),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::beatmap;

    fn run_map(osu_text: &str, mods_bits: u32, classic: bool, frames: &[ReplayFrame]) -> Engine {
        let map = beatmap::decode(osu_text).unwrap();
        let mods = Mods::from_legacy(mods_bits, classic).unwrap();
        let diff = crate::process::apply_difficulty_mods(map.difficulty, mods.hard_rock, mods.easy);
        let processed = crate::process::process(&map, diff, mods.classic_slider_behaviour, mods.hard_rock);
        let mut engine = Engine::new(processed, &mods);
        engine.run(frames);
        engine
    }

    fn run_map_lazer_classic(osu_text: &str, frames: &[ReplayFrame]) -> Engine {
        let map = beatmap::decode(osu_text).unwrap();
        let mut mods = Mods::from_legacy(0, false).unwrap();
        mods.apply_classic_settings(true, true, true);
        let diff = crate::process::apply_difficulty_mods(map.difficulty, mods.hard_rock, mods.easy);
        let processed = crate::process::process(&map, diff, mods.classic_slider_behaviour, mods.hard_rock);
        let mut engine = Engine::new(processed, &mods);
        engine.run(frames);
        engine
    }

    #[test]
    fn hit_windows_miss_window_is_400ms() {
        let w = HitWindows::from_od(8.0);
        assert_eq!(w.window_for(HitResult::Miss), MISS_WINDOW);
        assert_eq!(w.window_for(HitResult::Meh), 120.0 - 0.5);
    }

    #[test]
    fn simultaneous_press_both_keys_keeps_tracking_on_remaining_key() {
        // Reproduces GLORYHAMMER (row 11368): pressing Left+Right on the same
        // replay frame on a repeat slider head, then releasing Left and holding Right.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|240:100,3,140
";
        // Slider span_duration = 500ms, 3 spans -> end_time = 2500.
        let frames = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: true, smoke: false },
            ReplayFrame { time: 1050.0, position: (114.0, 100.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 1500.0, position: (240.0, 100.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 2000.0, position: (100.0, 100.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 2500.0, position: (240.0, 100.0), left: false, right: true, smoke: false },
        ];
        let engine = run_map(osu, 0, true, &frames);
        // All nested objects (head, repeats, tail) and the slider itself should hit.
        assert!(engine.timeline.iter().any(|e| e.label == "slider" && e.result == HitResult::Great));
        assert!(engine.timeline.iter().all(|e| hit_result_ext::is_hit(e.result)));
    }

    #[test]
    fn early_shake_then_hit_with_other_key_tracks() {
        // Early hover press with Left shakes the head, then Left is released
        // and Right hits the head and holds through the slider.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|240:100,1,140
";
        let frames = vec![
            ReplayFrame { time: 550.0, position: (100.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 600.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 1500.0, position: (240.0, 100.0), left: false, right: true, smoke: false },
        ];
        let engine = run_map(osu, 0, false, &frames);
        assert_eq!(engine.shakes.len(), 1);
        assert!(engine.timeline.iter().any(|e| e.label == "tail" && e.result == HitResult::SliderTailHit));
    }

    #[test]
    fn classic_faded_slider_head_does_not_block_object_underneath() {
        // Reproduces Mayday [2B] (rows 5725/5776): a classic slider whose head
        // missed and expired (after jt + 101ms) must not intercept input meant
        // for an overlapping object underneath, while before expiry (even past
        // start_time + windows.meh) it STILL blocks input.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
200,200,1000,2,0,L|400:200,1,280
210,200,1300,1,0,0:0:0:0:
";
        // Slider runs 1000..2000 (not AllJudged at t=1300).
        // OD8 meh window = 119.5ms -> head misses on first 60Hz tick >= 1120 (jt ~ 1133)
        // and expires at jt + 101 (~1234).
        // Cursor at (205,200) hovers both objects without stacking (dist=10 >= 3);
        // clicking at t=1300 must reach and hit the circle at object_index 1.
        let frames = vec![
            ReplayFrame { time: 500.0, position: (205.0, 200.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1130.0, position: (205.0, 200.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1300.0, position: (205.0, 200.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1350.0, position: (205.0, 200.0), left: false, right: false, smoke: false },
        ];
        let engine = run_map_lazer_classic(osu, &frames);
        let circle_ev = engine.timeline.iter().find(|e| e.object_index == 1 && e.label == "circle").unwrap();
        assert_eq!(circle_ev.result, HitResult::Great);
    }

    #[test]
    fn classic_missed_slider_head_still_blocks_until_lifetime_end() {
        // Missed slider head (jt ~ 1133, LifetimeEnd ~ 1234) must still block a click
        // at t=1180 (which is < jt + 101) while allowing the circle to be hit later
        // or missing cleanly if not clicked again.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
200,200,1000,2,0,L|400:200,1,280
210,200,1180,1,0,0:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 500.0, position: (205.0, 200.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1180.0, position: (205.0, 200.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1200.0, position: (205.0, 200.0), left: false, right: false, smoke: false },
        ];
        let engine = run_map_lazer_classic(osu, &frames);
        let circle_ev = engine.timeline.iter().find(|e| e.object_index == 1 && e.label == "circle").unwrap();
        assert_eq!(circle_ev.result, HitResult::Miss);
    }

    #[test]
    fn classic_hit_slider_head_blocks_until_801ms_then_unblocks() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
200,200,1000,2,0,L|400:200,1,700
210,200,1900,1,0,0:0:0:0:
";
        // Slider runs 1000..3500 (not AllJudged at t=1750 or t=1900).
        // Head hit at t=1000 -> head_lifetime_end = 1801.
        // Click at t=1750 (< 1801) is blocked by head; click at t=1900 (>= 1801) hits circle!
        let frames_blocked = vec![
            ReplayFrame { time: 500.0, position: (205.0, 200.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (205.0, 200.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1050.0, position: (205.0, 200.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1750.0, position: (205.0, 200.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1780.0, position: (205.0, 200.0), left: false, right: false, smoke: false },
        ];
        let blocked = run_map_lazer_classic(osu, &frames_blocked);
        let circle_blocked = blocked.timeline.iter().find(|e| e.object_index == 1 && e.label == "circle").unwrap();
        assert_eq!(circle_blocked.result, HitResult::Miss);
        assert!(circle_blocked.time > 1900.0, "click at 1750 must be blocked, got time {}", circle_blocked.time);

        let frames_unblocked = vec![
            ReplayFrame { time: 500.0, position: (205.0, 200.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (205.0, 200.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1050.0, position: (205.0, 200.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1900.0, position: (205.0, 200.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1930.0, position: (205.0, 200.0), left: false, right: false, smoke: false },
        ];
        let unblocked = run_map_lazer_classic(osu, &frames_unblocked);
        let circle_unblocked = unblocked.timeline.iter().find(|e| e.object_index == 1 && e.label == "circle").unwrap();
        assert_eq!(circle_unblocked.result, HitResult::Great);
    }

    #[test]
    fn stable_slider_head_blocks_overlapping_objects_until_slider_ends() {
        // 1. Overlapping sliders with `end_time + 3 >= next.start_time` (2B / immediate
        //    transition: Slider 0 1000..1250, Slider 1 1250..1500, OD0 -> Hit50=200ms):
        //    - A click at t=1100 (within Slider 0's Hit50=1200) is absorbed by Slider 0's
        //      hovered head because the slider remains selectable within Hit50.
        //    - A click at t=1210 (past Slider 0's Hit50=1200, while Slider 0 is still active)
        //      is NOT notelocked and hits Slider 1 immediately.
        let osu_sliders = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:0
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,1000,4,1,0,100,1,0
[HitObjects]
100,50,1000,2,0,L|135:50,1,35
100,80,1250,2,0,L|135:80,1,35
";
        let frames_immediate = vec![
            ReplayFrame { time: 500.0, position: (100.0, 65.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 65.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 1100.0, position: (100.0, 65.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1125.0, position: (100.0, 65.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1210.0, position: (100.0, 65.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1225.0, position: (100.0, 65.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1250.0, position: (100.0, 65.0), left: false, right: false, smoke: false },
        ];
        let e_imm = run_map(osu_sliders, 0, true, &frames_immediate);
        let h0 = e_imm.timeline.iter().find(|e| e.object_index == 0 && e.label == "head").unwrap();
        let h1 = e_imm.timeline.iter().find(|e| e.object_index == 1 && e.label == "head").unwrap();
        assert_eq!(h0.result, HitResult::LargeTickHit);
        assert_eq!(h1.result, HitResult::LargeTickHit);
        assert_eq!(h1.time, 1210.0);

        // 2. Post-slider overlapping object (`end_time + 3 < next.start_time`, even after
        //    a missed slider head at 1130) IS blocked until the slider finishes (t=2000),
        //    with no lazer 801ms head_expired cutoff.
        let osu_post_slider = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
200,200,1000,2,0,L|480:200,1,280
210,200,2005,1,0,0:0:0:0:
";
        let frames_missed = vec![
            ReplayFrame { time: 500.0, position: (205.0, 200.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1130.0, position: (205.0, 200.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1700.0, position: (205.0, 200.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1750.0, position: (205.0, 200.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 2005.0, position: (205.0, 200.0), left: false, right: false, smoke: false },
        ];
        let e_missed = run_map(osu_post_slider, 0, true, &frames_missed);
        assert!(!e_missed.shakes.is_empty(), "click at 1700 on post-slider circle must shake while slider is active");
        let c1 = e_missed.timeline.iter().find(|e| e.object_index == 1 && e.label == "circle").unwrap();
        assert_eq!(c1.result, HitResult::Miss);
        assert!(c1.time > 2005.0);
    }

    #[test]
    fn stable_ultra_short_slider_emits_delayed_head_miss_after_end() {
        // beat_length=200, SV=1.4 -> 0.7 px/ms -> length 35 = 50ms slider (1000..1050).
        // OD8 Hit50 = 120ms -> head miss window expires after t=1120 (well after slider end!).
        // Circle 1 at t=1100 is not blocked by already-judged slider 0; unhit head emits
        // delayed `LargeTickMiss` at t > 1120 and resets combo (`danser-go` `slider.go`).
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,200,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|135:100,1,35
300,100,1100,1,0,0:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 500.0, position: (300.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1050.0, position: (300.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1100.0, position: (300.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1110.0, position: (300.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1150.0, position: (300.0, 100.0), left: false, right: false, smoke: false },
        ];
        let e = run_map(osu, 0, true, &frames);
        let slider = e.timeline.iter().find(|ev| ev.label == "slider").unwrap();
        let head = e.timeline.iter().find(|ev| ev.label == "head").unwrap();
        let circle = e.timeline.iter().find(|ev| ev.label == "circle").unwrap();
        assert_eq!(slider.time, 1050.0);
        assert_eq!(circle.result, HitResult::Great);
        assert_eq!(head.result, HitResult::LargeTickMiss);
        assert!(head.time > 1120.0, "delayed head miss must fire after start+Hit50 (1120), got {}", head.time);
        assert_eq!(head.combo, 0, "delayed head miss resets combo");
    }

    #[test]
    fn dt_reference_grid_aligns_to_25ms_lattice() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
200,200,2000,1,0,0:0:0:0:
";
        let engine = run_map(osu, 64, false, &[]);
        // DT 1.5x snapshots must sit on exact multiples of 25ms (1000/60 * 1.5).
        assert!(!engine.snapshots.is_empty());
        for s in &engine.snapshots {
            let rem = (s.time / 25.0).fract().abs();
            assert!(rem < 1e-6 || (1.0 - rem) < 1e-6, "off-grid DT snapshot time {}", s.time);
        }
    }

    #[test]
    fn non_classic_simultaneous_timeout_misses_preserve_start_time_order() {
        // Two circles 2ms apart timing out on the same 60Hz frame must emit
        // object 0's miss before object 1's miss via HandleHit.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
300,100,1002,1,0,0:0:0:0:
";
        let engine = run_map(osu, 0, false, &[]);
        assert_eq!(engine.timeline.len(), 2);
        assert_eq!(engine.timeline[0].object_index, 0);
        assert_eq!(engine.timeline[1].object_index, 1);
    }

    #[test]
    fn non_classic_health_gives_combo_end_bonus_on_slider_and_ignores_spinner_tick_miss_fail() {
        // Slider ending a combo must grant the +0.07 Perfect combo-end bonus
        // even though the slider body itself is IgnoreHit (base +0.0).
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|200:100,1,100
300,100,2000,5,0,0:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1500.0, position: (200.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1600.0, position: (300.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 2000.0, position: (300.0, 100.0), left: true, right: false, smoke: false },
        ];
        let engine = run_map(osu, 0, false, &frames);
        let slider_idx = engine.timeline.iter().position(|e| e.label == "slider").unwrap();
        let prev_hp = engine.health.events[slider_idx - 1].1;
        let slider_hp = engine.health.events[slider_idx].1;
        // Without the +0.07 combo-end bonus on the slider, HP could only drain between tail and slider end.
        assert!(slider_hp > prev_hp, "expected slider combo-end bonus: prev={prev_hp}, after={slider_hp}");
    }

    #[test]
    fn spun_out_auto_completes_spinner_with_no_bonus_ticks() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
256,192,1000,12,0,4000
";
        // No user frames at all — SpunOut must auto-complete as Great with SmallBonus ticks and zero LargeBonus ticks.
        for mod_bits in [crate::mods::legacy_bits::SPUN_OUT, crate::mods::legacy_bits::SPUN_OUT | crate::mods::legacy_bits::DOUBLETIME] {
            let engine = run_map(osu, mod_bits, false, &[]);
            let spin = engine.timeline.iter().find(|e| e.label == "spinner").unwrap();
            assert_eq!(spin.result, HitResult::Great);
            assert!(engine.timeline.iter().any(|e| e.result == HitResult::SmallBonus));
            assert!(engine.timeline.iter().all(|e| e.result != HitResult::LargeBonus));
        }
    }

    #[test]
    fn relax_legacy_auto_clicks_hovered_circle_with_leniency_and_holds_slider() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:9
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
200,200,2000,2,0,L|340:200,1,140
";
        // No button presses in frames — legacy RX automatically clicks & holds.
        let frames = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1900.0, position: (200.0, 200.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 2000.0, position: (200.0, 200.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 2500.0, position: (340.0, 200.0), left: false, right: false, smoke: false },
        ];
        let engine = run_map(osu, crate::mods::legacy_bits::RELAX, true, &frames);
        let circle = engine.timeline.iter().find(|e| e.object_index == 0 && e.label == "circle").unwrap();
        assert_eq!(circle.result, HitResult::Great);
        let slider = engine.timeline.iter().find(|e| e.object_index == 1 && e.label == "slider").unwrap();
        assert_eq!(slider.result, HitResult::Great);
        assert_eq!(engine.score.highest_combo, 3);
    }

    #[test]
    fn autopilot_classic_uses_200ms_hittable_range_and_moves_cursor() {
        // Reproduces TestSceneLegacyHitPolicy AP range check (200ms vs 400ms):
        // early click at -250ms while hovered shakes instead of missing, clicking
        // at t=1000 hits Great, and holding through a slider while the replay's
        // next frame drifts to (0,0) still tracks because `OsuModAutopilot.Update`
        // moves the cursor in Playfield.Update().
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
256,500,1000,1,0,0:0:0:0:
200,200,2000,2,0,L|340:200,1,140
";
        let frames = vec![
            ReplayFrame { time: 500.0, position: (256.0, 500.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 750.0, position: (256.0, 500.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 780.0, position: (256.0, 500.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (256.0, 500.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1040.0, position: (256.0, 500.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 2000.0, position: (200.0, 200.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 2600.0, position: (0.0, 0.0), left: false, right: false, smoke: false },
        ];
        let engine = run_map(osu, crate::mods::legacy_bits::AUTOPILOT, true, &frames);
        assert!(!engine.shakes.is_empty());
        let c0 = engine.timeline.iter().find(|e| e.object_index == 0 && e.label == "circle").unwrap();
        let slider = engine.timeline.iter().find(|e| e.object_index == 1 && e.label == "slider").unwrap();
        assert_eq!(c0.result, HitResult::Great);
        assert_eq!(slider.result, HitResult::Great);
    }

    #[test]
    fn autoplay_generates_frames_and_achieves_perfect_combo() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,2000,1,0,0:0:0:0:
200,200,2500,2,0,L|340:200,1,140
256,192,3500,12,0,6500
";
        let engine = run_map(osu, crate::mods::legacy_bits::AUTO, false, &[]);
        assert_eq!(engine.score.get_count(HitResult::Miss), 0);
        let circle = engine.timeline.iter().find(|e| e.label == "circle").unwrap();
        assert_eq!(circle.result, HitResult::Great);
        let slider = engine.timeline.iter().find(|e| e.label == "slider").unwrap();
        assert_eq!(slider.result, HitResult::IgnoreHit);
        let spinner = engine.timeline.iter().find(|e| e.label == "spinner").unwrap();
        assert_eq!(spinner.result, HitResult::Great);
    }

    #[test]
    fn stable_slider_breaks_counts_only_classic_combo_breaks() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|240:100,1,140
";
        // 1. Classic: miss head, catch tail -> body Ok, 1 LargeTickMiss -> 1 SB, 0 Miss.
        let frames_head_sb = vec![
            ReplayFrame { time: 500.0, position: (240.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1150.0, position: (240.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1400.0, position: (240.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1500.0, position: (240.0, 100.0), left: true, right: false, smoke: false },
        ];
        let e1 = run_map(osu, 0, true, &frames_head_sb);
        assert_eq!(e1.score.get_count(HitResult::Miss), 0);
        assert_eq!(e1.stable_slider_breaks(), 1);

        // 2. Classic: hit head, drop tail only -> body Ok, SmallTickMiss (no combo break) -> 0 SB, 0 Miss.
        let frames_tail_drop = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1020.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
        ];
        let e2 = run_map(osu, 0, true, &frames_tail_drop);
        assert_eq!(e2.score.get_count(HitResult::Miss), 0);
        assert_eq!(e2.score.get_count(HitResult::SmallTickMiss), 1);
        assert_eq!(e2.stable_slider_breaks(), 0);

        // 3. Classic: miss entire slider -> body Miss -> 0 SB, 1 Miss.
        let e3 = run_map(osu, 0, true, &[]);
        assert_eq!(e3.score.get_count(HitResult::Miss), 1);
        assert_eq!(e3.stable_slider_breaks(), 0);

        // 4. Lazer: miss head, catch tail -> head Miss (already counted in miss) -> 0 SB, 1 Miss.
        let e4 = run_map(osu, 0, false, &frames_head_sb);
        assert_eq!(e4.score.get_count(HitResult::Miss), 1);
        assert_eq!(e4.stable_slider_breaks(), 0);

        // 5. With tick: hit head, drop tick, catch tail -> classic=1 SB, lazer=0 SB.
        let osu_with_tick = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|380:100,1,280
";
        let frames_tick_sb = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1100.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1800.0, position: (380.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 2050.0, position: (380.0, 100.0), left: true, right: false, smoke: false },
        ];
        let e5_classic = run_map(osu_with_tick, 0, true, &frames_tick_sb);
        assert_eq!(e5_classic.score.get_count(HitResult::Miss), 0);
        assert_eq!(e5_classic.stable_slider_breaks(), 1);

        let e5_lazer = run_map(osu_with_tick, 0, false, &frames_tick_sb);
        assert_eq!(e5_lazer.score.get_count(HitResult::Miss), 0);
        assert_eq!(e5_lazer.stable_slider_breaks(), 0);

        // 6. Multi-tick slider (beat_length=500, SV=1.4 -> 0.28 px/ms; length 420 -> 1500ms,
        //    ticks at 1500 & 2000, tail at 2500):
        //    - Consecutive misses (head + tick0) then catch tick1 & tail -> 1 SB.
        //    - Miss head, re-catch tick0, miss tick1, catch tail -> 2 SBs.
        let osu_multi_tick = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|520:100,1,420
";
        let frames_consecutive_sb = vec![
            ReplayFrame { time: 500.0, position: (380.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1950.0, position: (380.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 2050.0, position: (380.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 2450.0, position: (520.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 2550.0, position: (520.0, 100.0), left: true, right: false, smoke: false },
        ];
        let e6a = run_map(osu_multi_tick, 0, true, &frames_consecutive_sb);
        assert_eq!(e6a.score.get_count(HitResult::Miss), 0);
        assert_eq!(e6a.stable_slider_breaks(), 1);

        let frames_two_sb = vec![
            ReplayFrame { time: 500.0, position: (240.0, 100.0), left: false, right: false, smoke: false },
            // Start tracking on tick0 (t=1500, x=240; at t=1450 ball is at x=226, dist 14 < 36).
            ReplayFrame { time: 1450.0, position: (240.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1550.0, position: (240.0, 100.0), left: true, right: false, smoke: false },
            // Release so tick1 (t=2000, x=380) is missed -> 2nd SB run.
            ReplayFrame { time: 1600.0, position: (240.0, 100.0), left: false, right: false, smoke: false },
            // Re-catch tail (t=2500, x=520; at t=2450 ball is at x=506, dist 14 < 36).
            ReplayFrame { time: 2450.0, position: (520.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 2550.0, position: (520.0, 100.0), left: true, right: false, smoke: false },
        ];
        let e6b = run_map(osu_multi_tick, 0, true, &frames_two_sb);
        assert_eq!(e6b.score.get_count(HitResult::Miss), 0);
        assert_eq!(e6b.stable_slider_breaks(), 2);

        // 7. Lazer + OsuModClassic stays isolated (returns 0 SB even on slider break).
        let e7 = run_map_lazer_classic(osu, &frames_head_sb);
        assert_eq!(e7.stable_slider_breaks(), 0);
    }

    #[test]
    fn classic_slider_tail_drop_and_body_combo_match_stable() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|240:100,1,140
";
        // 1. Classic: hit head, drop tail only -> body Ok, SmallTickMiss=1, highest_combo=1 (no +1 on body).
        let frames_tail_drop = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1020.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
        ];
        let e_tail_drop = run_map(osu, 0, true, &frames_tail_drop);
        assert_eq!(e_tail_drop.score.get_count(HitResult::Ok), 1);
        assert_eq!(e_tail_drop.score.get_count(HitResult::SmallTickMiss), 1);
        assert_eq!(e_tail_drop.score.highest_combo, 1);

        // 2. Classic: miss head, catch tail -> body Ok, highest_combo=1.
        let frames_head_sb = vec![
            ReplayFrame { time: 500.0, position: (240.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1150.0, position: (240.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1400.0, position: (240.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1500.0, position: (240.0, 100.0), left: true, right: false, smoke: false },
        ];
        let e_head_sb = run_map(osu, 0, true, &frames_head_sb);
        assert_eq!(e_head_sb.score.get_count(HitResult::Ok), 1);
        assert_eq!(e_head_sb.score.highest_combo, 1);

        // 3. Classic: full hit (head + tail) -> body Great, highest_combo=2.
        let frames_full = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1500.0, position: (240.0, 100.0), left: true, right: false, smoke: false },
        ];
        let e_full = run_map(osu, 0, true, &frames_full);
        assert_eq!(e_full.score.get_count(HitResult::Great), 1);
        assert_eq!(e_full.score.highest_combo, 2);

        // 4. Classic with tick: hit head, drop tick and tail -> body Meh, highest_combo=1, final combo=0.
        let osu_with_tick = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|380:100,1,280
";
        let frames_drop_tick_tail = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1100.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
        ];
        let e_tick_tail_drop = run_map(osu_with_tick, 0, true, &frames_drop_tick_tail);
        assert_eq!(e_tick_tail_drop.score.get_count(HitResult::Meh), 1);
        assert_eq!(e_tick_tail_drop.score.highest_combo, 1);
        assert_eq!(e_tick_tail_drop.score.combo, 0);
    }

    #[test]
    fn stable_integer_tail_time_matches_keyframe_before_float_tail() {
        // beat_length = 411.76 -> duration = 0.725 * 411.76 = 298.526ms
        // start = 1000.0, end = 1298.526
        // float tail = 1262.526; stable int tail = max(1000 + 298/2, 1298 - 36) = 1262.
        // Keyframe at 1262 is held, released at 1263 -> stable catches tail (Great)!
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,411.76,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|201.5:100,1,101.5
";
        let frames = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1262.0, position: (201.5, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1263.0, position: (201.5, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1320.0, position: (201.5, 100.0), left: false, right: false, smoke: false },
        ];
        let e = run_map(osu, 0, true, &frames);
        assert_eq!(e.score.get_count(HitResult::Great), 1);
        assert_eq!(e.score.get_count(HitResult::SmallTickHit), 1);
        assert_eq!(e.score.get_count(HitResult::SmallTickMiss), 0);
        assert_eq!(e.score.highest_combo, 2);
    }

    #[test]
    fn stable_single_point_tail_check_does_not_rescue_after_tail_time() {
        // Slider 1000..1500 -> stable tail = 1464.
        // Cursor is outside follow circle (2.4 * 36.48 = 87.55) at t=1464,
        // then moves back inside at t=1466 -> stable must NOT rescue the tail.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|240:100,1,140
";
        let frames = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1464.0, position: (240.0, 200.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1466.0, position: (240.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1520.0, position: (240.0, 100.0), left: false, right: false, smoke: false },
        ];
        let e = run_map(osu, 0, true, &frames);
        assert_eq!(e.score.get_count(HitResult::Ok), 1);
        assert_eq!(e.score.get_count(HitResult::SmallTickMiss), 1);
        assert_eq!(e.score.highest_combo, 1);
    }

    #[test]
    fn stable_short_slider_clamps_tail_to_half_duration() {
        // beat_length = 200 -> duration = 0.25 * 200 = 50ms (start=1000, end=1050).
        // Unclamped end - 36 = 1014; clamped max(1000 + 50/2, 1050 - 36) = 1025.
        // Keyframe at 1014 is held, released at 1020 (before 1025) -> stable drops tail!
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,200,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|135:100,1,35
";
        let frames = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1014.0, position: (135.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1020.0, position: (135.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1025.0, position: (135.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1060.0, position: (135.0, 100.0), left: false, right: false, smoke: false },
        ];
        let e = run_map(osu, 0, true, &frames);
        assert_eq!(e.score.get_count(HitResult::Ok), 1);
        assert_eq!(e.score.get_count(HitResult::SmallTickMiss), 1);
        assert_eq!(e.score.highest_combo, 1);
    }

    #[test]
    fn lazer_zero_delta_key_swap_preserves_slider_tracking() {
        // CS 4.5 -> 1.0r = 34.24px, expanded follow circle 2.4r = 82.18px.
        // At t = 1250ms, slider ball is at (170, 100); cursor at (170, 150) is
        // 50px away (outside 1.0r, inside 2.4r). A same-timestamp (dt == 0)
        // Left-release + Right-press swap must keep tracking alive and hit the
        // slider tail, matching live osu!lazer gameplay (reproduces score 8174143057).
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4.5
OverallDifficulty:9
ApproachRate:9.5
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|240:100,1,140
";
        let frames = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1100.0, position: (140.0, 120.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1240.0, position: (170.0, 150.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1250.0, position: (170.0, 150.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1250.0, position: (170.0, 150.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 1350.0, position: (200.0, 140.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 1520.0, position: (240.0, 100.0), left: false, right: true, smoke: false },
        ];
        let e = run_map(osu, 0, false, &frames);
        assert_eq!(e.score.get_count(HitResult::SliderTailHit), 1);
        assert_eq!(e.score.highest_combo, 2);
    }

    #[test]
    fn stable_same_frame_double_tap_assigns_second_key_to_slider_head() {
        // Circle at (100, 100), Slider head at (300, 100) — both hit on the same frame
        // with Left+Right rising edges? Actually a single cursor hits stacked objects:
        // Circle at t=1000, Slider starting at t=1005 at the exact same position (100, 100).
        // Left consumes Circle; Right consumes Slider head and owns `stable_down_button = 2`.
        // Releasing Left while holding Right through the slider must keep tracking alive.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
100,100,1005,2,0,L|240:100,1,140
";
        let frames = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: true, smoke: false },
            ReplayFrame { time: 1050.0, position: (114.0, 100.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 1200.0, position: (156.0, 100.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 1350.0, position: (198.0, 100.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 1505.0, position: (240.0, 100.0), left: false, right: true, smoke: false },
        ];
        let e = run_map(osu, 0, true, &frames);
        // Circle hit Great + Slider hit Great (all nested pieces hit).
        assert_eq!(e.score.get_count(HitResult::Great), 2);
        assert_eq!(e.score.get_count(HitResult::Miss), 0);
        assert_eq!(e.score.get_count(HitResult::LargeTickMiss), 0);
    }

    #[test]
    fn stable_same_frame_double_tap_on_notelock_consumes_both_keys_and_blocks_under_slider() {
        // Object 0 at t=1000 (not yet judged), Object 1 at t=1500 (notelocked while t=1200).
        // Pressing Left+Right on the same frame at Object 1's position must produce only ONE shake.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
300,100,1500,1,0,0:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 500.0, position: (300.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1200.0, position: (300.0, 100.0), left: true, right: true, smoke: false },
        ];
        let e = run_map(osu, 0, true, &frames);
        assert_eq!(e.shakes.len(), 1);
    }

    #[test]
    fn stable_spinner_physics_spun_out_and_bonus_ticks() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
256,192,1000,12,0,4000
";
        // Active clockwise spinning at ~450 RPM should clear the spinner with Great
        // and emit bonus ticks (`SmallBonus` and `LargeBonus`) + `"sspin"` HP markers.
        let mut frames = vec![ReplayFrame {
            time: 980.0,
            position: (306.0, 192.0),
            left: false,
            right: false,
            smoke: false,
        }];
        let mut t = 1000.0;
        let mut angle = 0.0f64;
        while t <= 4020.0 {
            angle += 0.72; // ~0.72 rad per 16ms -> ~0.045 rad/ms (~430 RPM)
            let x = 256.0 + 60.0 * angle.cos() as f32;
            let y = 192.0 + 60.0 * angle.sin() as f32;
            frames.push(ReplayFrame { time: t, position: (x, y), left: true, right: false, smoke: false });
            t += 16.0;
        }
        let e = run_map(osu, 0, true, &frames);
        let spin = e.timeline.iter().find(|ev| ev.label == "spinner").unwrap();
        assert_eq!(spin.result, HitResult::Great);
        assert!(e.timeline.iter().any(|ev| ev.result == HitResult::SmallBonus));
        assert!(e.timeline.iter().any(|ev| ev.label == "sspin"));
        // Post-20190510 stable replay populates spinner_ranges for 0.25x passive drain.
        assert_eq!(e.health.spinner_ranges, vec![(1000.0, 4000.0)]);
    }

    #[test]
    fn stable_hp_preempt_drain_start_and_halftime_scaling() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
300,100,2000,5,0,0:0:0:0:
";
        let nm = run_map(osu, 0, true, &[]);
        // Stable drains from first_object.start - preempt (AR9 -> 600ms preempt -> 400ms).
        assert!((nm.health.drain_start - 400.0).abs() < 1e-6);

        let ht = run_map(osu, crate::mods::legacy_bits::HALFTIME, true, &[]);
        // HalfTime scales passive drain rate by 0.75x.
        assert!((ht.health.drain_rate - nm.health.drain_rate * 0.75).abs() < 1e-12);
    }

    #[test]
    fn stable_hp_combo_end_slider_grants_geki_bonus() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
200,100,2000,2,0,L|340:100,1,140
300,100,4000,5,0,0:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1100.0, position: (200.0, 100.0), left: false, right: false, smoke: false },
            // Miss first circle? No, hit first circle, miss slider tail? Wait: to see HP rise
            // on the combo-end slider, drop HP first by missing circle 0 so HP < 1.0.
            ReplayFrame { time: 2000.0, position: (200.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 2250.0, position: (270.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 2500.0, position: (340.0, 100.0), left: true, right: false, smoke: false },
        ];
        // Miss circle 0 (start with cursor far away), hit slider 1 completely -> Mu bonus (+0.03 * mult) on top of Great (+0.03 * mult).
        let miss_first_frames = vec![
            ReplayFrame { time: 500.0, position: (400.0, 300.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1900.0, position: (200.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 2000.0, position: (200.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 2250.0, position: (270.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 2500.0, position: (340.0, 100.0), left: true, right: false, smoke: false },
        ];
        let _ = frames;
        let e = run_map(osu, 0, true, &miss_first_frames);
        let slider_idx = e.timeline.iter().position(|ev| ev.label == "slider").unwrap();
        let prev_hp = e.health.events[slider_idx - 1].1;
        let after_hp = e.health.events[slider_idx].1;
        // Without combo-end bonus, HP gain would be ~0.03*mult minus drain; with Mu bonus it's ~0.06*mult minus drain (>0.05).
        assert!(after_hp - prev_hp > 0.045, "expected combo-end Mu bonus on slider: prev={prev_hp}, after={after_hp}");
    }

    #[test]
    fn lazer_classic_mod_stays_isolated_from_stable_scoring_accuracy_combo_and_health() {
        // Lazer replay with OsuModClassic enabled (is_legacy_replay == false):
        // - Must use Lazer weighted accuracy, NOT stable classic_accuracy().
        // - Must use Lazer OsuModClassic combo order (tail SmallTickHit holds combo;
        //   slider body Great/Ok/Meh increments combo).
        // - Must NOT enable ScoreV1 (score_v1() == 0).
        // - Must use Lazer OsuLegacyHealthProcessor (drain_start == first object start,
        //   spinner_ranges empty).
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|240:100,1,140
256,192,2500,12,0,4000
";
        let frames = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1250.0, position: (170.0, 100.0), left: true, right: false, smoke: false },
            // Drop slider tail at 1464 -> head Great-tick + tick Great-tick + tail SmallTickMiss -> slider body Ok.
            ReplayFrame { time: 1450.0, position: (400.0, 300.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1600.0, position: (400.0, 300.0), left: false, right: false, smoke: false },
        ];
        let mut engine = run_map_lazer_classic(osu, &frames);
        // Calling set_legacy_replay_version on a lazer replay must be a no-op.
        engine.set_legacy_replay_version(20180101);
        assert!(!engine.old_spinner_scoring);
        assert!(!engine.old_post_handling);

        // Display accuracy stays Lazer weighted accuracy, distinct from classic_accuracy().
        assert!((engine.display_accuracy() - engine.score.accuracy()).abs() < 1e-12);
        assert!(engine.score.accuracy() != engine.score.classic_accuracy());

        // ScoreV1 is never enabled for Lazer Classic.
        assert_eq!(engine.score.score_v1(), 0);

        // Lazer Classic combo: tail SmallTickMiss holds combo (does not decrement/reset);
        // slider body Ok increments combo instead of holding it.
        let body = engine.timeline.iter().find(|e| e.label == "slider").unwrap();
        let tail = engine.timeline.iter().find(|e| e.label == "tail").unwrap();
        assert_eq!(body.result, HitResult::Ok);
        assert!(body.combo > tail.combo, "lazer classic slider body must increment combo: tail={}, body={}", tail.combo, body.combo);

        // Lazer OsuLegacyHealthProcessor starts at first object start (1000.0), not start - preempt (400.0),
        // and leaves spinner_ranges empty.
        assert!((engine.health.drain_start - 1000.0).abs() < 1e-6);
        assert!(engine.health.spinner_ranges.is_empty());
    }

    #[test]
    fn stable_spinner_visual_total_rotation_uses_180_per_half_spin() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:5
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
256,192,1000,12,0,4000
";
        let mut frames = Vec::new();
        for i in 0..=180 {
            frames.push(ReplayFrame {
                time: 1000.0 + i as f64 * (1000.0 / 60.0),
                position: (256.0, 192.0),
                left: false,
                right: false,
                smoke: false,
            });
        }
        let engine = run_map(osu, crate::mods::legacy_bits::SPUN_OUT, true, &frames);
        let rt = engine.runtime[0].spinner.as_ref().unwrap();
        assert!(rt.stable_rotation_count_f > 2.0, "spinner should have spun");
        let expected_deg = rt.stable_rotation_count_f * 180.0;
        assert!(
            (rt.total_rotation() - expected_deg).abs() < 1e-3,
            "expected {} deg (180 * half-spins {}), got {}",
            expected_deg,
            rt.stable_rotation_count_f,
            rt.total_rotation()
        );
    }

    #[test]
    fn build_no_drain_drops_unbounded_breaks_and_merges_overlaps() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Events]
2,100,500
2,1200,2500
2,1500,2800
2,5500,7000
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:5
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
200,100,3000,1,0,0:0:0:0:
300,100,5000,1,0,0:0:0:0:
";
        for classic in [true, false] {
            let engine = run_map(osu, 0, classic, &[]);
            assert_eq!(engine.health.no_drain.len(), 1, "classic={classic}: {:?}", engine.health.no_drain);
            let (p0, p1) = engine.health.no_drain[0];
            assert!(p0.is_finite() && p1.is_finite());
            assert!((p0 - 1000.0).abs() < 1e-9 && (p1 - 3000.0).abs() < 1e-9);
            let span = crate::health::drain_span(&engine.health, 1000.0, 5000.0);
            assert!(span.is_finite() && (span - 2000.0).abs() < 1e-9);
        }
    }

    #[test]
    fn ez_mod_grants_two_extra_lives_before_failing() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:10
CircleSize:4
OverallDifficulty:5
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
100,100,1200,1,0,0:0:0:0:
100,100,1400,1,0,0:0:0:0:
100,100,1600,1,0,0:0:0:0:
";
        let miss_entry = |idx: usize, t: f64| TimelineEntry {
            time: t,
            object_index: idx,
            label: "circle".to_string(),
            result: HitResult::Miss,
            combo: 0,
            score: 0,
            classic_score: 0,
            accuracy: 0.0,
            unstable_rate: None,
            time_offset: 0.0,
            cursor: Vec2::new(0.0, 0.0),
        };
        let map = beatmap::decode(osu).unwrap();
        for classic in [true, false] {
            // NM fails immediately after HP hits zero.
            let nm_mods = Mods::from_legacy(0, classic).unwrap();
            let nm_diff = crate::process::apply_difficulty_mods(map.difficulty, false, false);
            let mut nm = Engine::new(crate::process::process(&map, nm_diff, nm_mods.classic_slider_behaviour, false), &nm_mods);
            nm.hp_drain = 10.0; // miss = -0.2 each -> 5 misses to reach 0.0
            nm.timeline = (0..5).map(|i| miss_entry(i.min(3), 1000.0 + i as f64 * 100.0)).collect();
            let nm_h = nm.build_health();
            assert!(nm_h.failed, "NM classic={classic} must fail on first HP zero");

            // Stable EZ recovers +0.8 on first 2 HP zeros (survives 12 misses, fails on 13th);
            // Lazer EZ restores to full 1.0 (survives 14 misses, fails on 15th).
            let ez_mods = Mods::from_legacy(crate::mods::legacy_bits::EASY, classic).unwrap();
            let ez_diff = crate::process::apply_difficulty_mods(map.difficulty, false, true);
            let mut ez = Engine::new(crate::process::process(&map, ez_diff, ez_mods.classic_slider_behaviour, false), &ez_mods);
            ez.hp_drain = 10.0; // miss = -0.2 each
            let survive_n = if classic { 12 } else { 14 };
            let second_zero = if classic { 8 } else { 9 };
            ez.timeline = (0..survive_n).map(|i| miss_entry(i.min(3), 1000.0 + i as f64 * 10.0)).collect();
            let h_survive = ez.build_health();
            assert!(!h_survive.failed, "EZ classic={classic} should survive after 2 recoveries ({survive_n} misses)");
            if classic {
                assert!(h_survive.events[4].1 > 0.7 && h_survive.events[4].1 < 0.85, "stable 1st recovery ~0.8, got {}", h_survive.events[4].1);
                assert!(h_survive.events[second_zero].1 > 0.7 && h_survive.events[second_zero].1 < 0.85, "stable 2nd recovery ~0.8, got {}", h_survive.events[second_zero].1);
            } else {
                assert!((h_survive.events[4].1 - 1.0).abs() < 1e-9, "lazer 1st recovery must be 1.0, got {}", h_survive.events[4].1);
                assert!((h_survive.events[second_zero].1 - 1.0).abs() < 1e-9, "lazer 2nd recovery must be 1.0, got {}", h_survive.events[second_zero].1);
            }

            ez.timeline.push(miss_entry(3, 1000.0 + survive_n as f64 * 10.0));
            let h_fail = ez.build_health();
            assert!(h_fail.failed, "EZ classic={classic} must fail on 3rd HP zero");

            // EZ + NF (both stable and lazer) short-circuits fail and does NOT consume/apply EZ recoveries.
            let eznf_mods = Mods::from_legacy(
                crate::mods::legacy_bits::EASY | crate::mods::legacy_bits::NOFAIL,
                classic,
            ).unwrap();
            let mut eznf = Engine::new(crate::process::process(&map, ez_diff, eznf_mods.classic_slider_behaviour, false), &eznf_mods);
            eznf.hp_drain = 10.0;
            eznf.timeline = (0..15).map(|i| miss_entry(i.min(3), 1000.0 + i as f64 * 10.0)).collect();
            let h_eznf = eznf.build_health();
            assert!(!h_eznf.failed, "EZ+NF classic={classic} must never fail");
            assert!(h_eznf.events[4].1 <= 1e-7, "EZ+NF classic={classic} must stay at 0 HP without recovery, got {}", h_eznf.events[4].1);
            assert!(h_eznf.events[14].1 <= 1e-7);
        }

        // Stable EZ + RX also short-circuits fail and does NOT trigger EZ recovery.
        let ezrx_mods = Mods::from_legacy(
            crate::mods::legacy_bits::EASY | crate::mods::legacy_bits::RELAX,
            true,
        ).unwrap();
        let ez_diff = crate::process::apply_difficulty_mods(map.difficulty, false, true);
        let mut ezrx = Engine::new(crate::process::process(&map, ez_diff, ezrx_mods.classic_slider_behaviour, false), &ezrx_mods);
        ezrx.hp_drain = 10.0;
        ezrx.timeline = (0..15).map(|i| miss_entry(i.min(3), 1000.0 + i as f64 * 10.0)).collect();
        let h_ezrx = ezrx.build_health();
        assert!(!h_ezrx.failed, "stable EZ+RX must never fail");
        assert!(h_ezrx.events[4].1 <= 1e-7, "stable EZ+RX must stay at 0 HP without recovery, got {}", h_ezrx.events[4].1);
    }

    #[test]
    fn old_beatmap_break_keeps_pre_break_drain_in_stable_only() {
        let make_map = |ver: i32| {
            format!(
                "osu file format v{ver}\n\
                 [General]\nMode: 0\n\
                 [Events]\n2,2000,4000\n\
                 [Difficulty]\nHPDrainRate:5\nCircleSize:4\nOverallDifficulty:5\nApproachRate:9\n\
                 [TimingPoints]\n0,500,4,1,0,100,1,0\n\
                 [HitObjects]\n100,100,1000,1,0,0:0:0:0:\n200,100,5000,1,0,0:0:0:0:\n"
            )
        };
        let v7_stable = run_map(&make_map(7), 0, true, &[]);
        assert_eq!(v7_stable.health.no_drain, vec![(2000.0, 5000.0)]);

        let v14_stable = run_map(&make_map(14), 0, true, &[]);
        assert_eq!(v14_stable.health.no_drain, vec![(1000.0, 5000.0)]);

        // Lazer intentionally does NOT emulate pre-v8 break draining.
        let v7_lazer = run_map(&make_map(7), 0, false, &[]);
        assert_eq!(v7_lazer.health.no_drain, vec![(1000.0, 5000.0)]);
    }

    #[test]
    fn out_of_order_timeline_events_stay_monotonic_without_double_drain() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:5
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
200,100,3000,1,0,0:0:0:0:
";
        let mk = |idx: usize, t: f64| TimelineEntry {
            time: t,
            object_index: idx,
            label: "circle".to_string(),
            result: HitResult::Great,
            combo: 1,
            score: 0,
            classic_score: 0,
            accuracy: 1.0,
            unstable_rate: None,
            time_offset: 0.0,
            cursor: Vec2::new(0.0, 0.0),
        };
        let map = beatmap::decode(osu).unwrap();
        for classic in [true, false] {
            let mods = Mods::from_legacy(0, classic).unwrap();
            let diff = crate::process::apply_difficulty_mods(map.difficulty, false, false);
            let mut e = Engine::new(crate::process::process(&map, diff, mods.classic_slider_behaviour, false), &mods);
            e.timeline = vec![mk(0, 2500.0), mk(1, 1500.0), mk(1, 2000.0)];
            let h = e.build_health();
            assert_eq!(h.events.len(), 3);
            assert!(h.events[0].0 <= h.events[1].0 && h.events[1].0 <= h.events[2].0, "classic={classic}: {:?}", h.events);
            assert!((h.events[0].0 - 2500.0).abs() < 1e-9);
            assert!((h.events[1].0 - 2500.0).abs() < 1e-9);
            assert!((h.events[2].0 - 2500.0).abs() < 1e-9);
            // Because ev_t is clamped to prev_t (2500), events 1 & 2 do NOT re-drain; Great only adds HP (clamped <= 1.0).
            assert!(h.events[1].1 >= h.events[0].1 - 1e-12);
            assert!(h.events[2].1 >= h.events[1].1 - 1e-12);
        }
    }

    #[test]
    fn set_score_multiplier_scales_both_total_and_classic_scores() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:5
ApproachRate:9
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 900.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: false, smoke: false },
        ];
        let map = beatmap::decode(osu).unwrap();
        let mods = Mods::from_legacy(crate::mods::legacy_bits::DOUBLETIME, false).unwrap();

        let mut base = Engine::new(crate::process::process(&map, map.difficulty, false, false), &mods);
        base.run(&frames);

        let mut with_tc = Engine::new(crate::process::process(&map, map.difficulty, false, false), &mods);
        with_tc.set_score_multiplier(mods.score_multiplier_v2() * 1.02);
        with_tc.run(&frames);

        let expected_total = crate::score::round_to_even(
            with_tc.score.total_score_without_mods() as f64 * (mods.score_multiplier_v2() * 1.02),
        ) as i64;
        assert_eq!(with_tc.score.total_score(), expected_total);
        assert!(with_tc.score.total_score() > base.score.total_score());
        assert!(with_tc.score.classic_display_score() > base.score.classic_display_score());
    }

    #[test]
    fn lazer_zero_delta_hold_then_release_preserves_slider_tail() {
        // Reproduces score 8189502061 object #943: an unchanged held frame (`S`)
        // inside the -36ms tail window followed by a dt == 0 key-release frame (`C`)
        // must tick before releasing so the slider tail still hits.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:4
CircleSize:3
OverallDifficulty:9.5
ApproachRate:9.7
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|135:100,1,35
";
        // velocity = 0.28 px/ms, duration = 125ms, end = 1125ms, tail window starts at 1089ms.
        // Using exact 1089ms ensures 1kHz substepping before 1089ms cannot mask a broken dt == 0 split.
        let frames = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 990.0, position: (100.0, 100.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 1080.0, position: (135.0, 100.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 1089.0, position: (135.0, 100.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 1089.0, position: (135.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1130.0, position: (135.0, 100.0), left: false, right: false, smoke: false },
        ];
        let e = run_map(osu, 0, false, &frames);
        assert_eq!(e.score.get_count(HitResult::Great), 1);
        assert_eq!(e.score.get_count(HitResult::SliderTailHit), 1);
        assert_eq!(e.score.highest_combo, 2);
    }

    #[test]
    fn lazer_zero_delta_repeated_hold_allows_delayed_tail_after_head_miss() {
        // Reproduces score 8189502061 object #160: short slider whose head times
        // out after end_time, with two dt == 0 unchanged held frames (`S -> S`)
        // at the head-miss millisecond before releasing 0.5ms later.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:4
CircleSize:3
OverallDifficulty:9.5
ApproachRate:9.7
SliderMultiplier:1.8
SliderTickRate:1
[TimingPoints]
0,352.94117647058823,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|145:100,1,45
";
        // CS 3 -> 1.0r = 40.96px, 2.4r = 98.304px.
        // Cursor at (145, 100) misses head hover (45 > 40.96) while staying inside follow area.
        // OD 9.5 -> meh = 104.5ms; duration = 88.2353ms, end = 1088.2353ms, head misses at 1105ms.
        let frames = vec![
            ReplayFrame { time: 500.0, position: (145.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 998.0, position: (145.0, 100.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 1105.0, position: (145.0, 100.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 1105.0, position: (145.0, 100.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 1105.5, position: (145.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1150.0, position: (145.0, 100.0), left: false, right: false, smoke: false },
        ];
        let e = run_map(osu, 0, false, &frames);
        assert_eq!(e.score.get_count(HitResult::Miss), 1);
        assert_eq!(e.score.get_count(HitResult::SliderTailHit), 1);
        assert_eq!(e.score.get_count(HitResult::IgnoreHit), 1);
        assert_eq!(e.score.highest_combo, 1);
    }

    #[test]
    fn lazer_slider_1khz_substep_hits_short_tail_window_between_60hz_grid() {
        // Reproduces score 8189502061 objects #10/#499/#831: fractional tail window
        // opens at 1071.2353ms between 60Hz ticks (1066.67ms and 1083.33ms), with
        // the key held at 1071ms and released at 1077ms. 1kHz substepping catches
        // the tail while outer visual snapshots stay on the exact 60Hz lattice.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:4
CircleSize:3
OverallDifficulty:9.5
ApproachRate:9.7
SliderMultiplier:1.8
SliderTickRate:1
[TimingPoints]
0,352.94117647058823,4,1,0,100,1,0
[HitObjects]
100,100,1019,2,0,L|145:100,1,45
";
        let frames = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1010.0, position: (100.0, 100.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 1071.0, position: (125.0, 100.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 1077.0, position: (125.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1120.0, position: (125.0, 100.0), left: false, right: false, smoke: false },
        ];
        let e = run_map(osu, 0, false, &frames);
        assert_eq!(e.score.get_count(HitResult::Great), 1);
        assert_eq!(e.score.get_count(HitResult::SliderTailHit), 1);
        assert_eq!(e.score.highest_combo, 2);
        assert!(!e.snapshots.is_empty());
        for s in &e.snapshots {
            let rem = (s.time / SIXTY_FRAME_TIME).fract().abs();
            assert!(rem < 1e-6 || (1.0 - rem) < 1e-6, "off-grid 60Hz snapshot time {}", s.time);
        }
    }

    #[test]
    fn stable_slider_polyline_end_time_hits_tail_on_4809258579_730() {
        // Score 4809258579 slider #730: L|250:180, 3 spans, len 36, start=81750.
        // Trimmed float32 Dst87 length = 35.99999237 -> raw end 81974.99995 -> floor 81974 (tail 81938).
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:9
ApproachRate:9.4
SliderMultiplier:1.8
SliderTickRate:0.5
[TimingPoints]
75000,300,4,1,1,80,1,0
75600,-125,4,1,1,80,0,0
[HitObjects]
214,169,81750,2,0,L|250:180,3,36,10|0|0|0,1:2|1:0|1:0|1:0,1:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 81700.0, position: (214.0, 169.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 81761.0, position: (214.0, 169.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 81840.0, position: (248.0, 179.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 81915.0, position: (238.5, 161.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 81938.0, position: (252.5, 154.4), left: false, right: true, smoke: false },
            ReplayFrame { time: 81946.0, position: (259.4, 149.5), left: false, right: false, smoke: false },
            ReplayFrame { time: 81974.0, position: (276.6, 132.0), left: false, right: false, smoke: false },
        ];
        let e = run_map(osu, 64, true, &frames);
        assert_eq!(e.runtime[0].slider.stable_end_time, 81974.0);
        assert_eq!(e.score.get_count(HitResult::SmallTickHit), 1);
        assert_eq!(e.score.get_count(HitResult::Great), 1);
    }

    #[test]
    fn stable_slider_polyline_end_time_hits_tail_on_4809258579_1258() {
        // Score 4809258579 slider #1258: P|351:323|332:334, 3 spans, len 40.5, start=153900.
        // Trimmed stable circular-arc length = 40.49999523 -> floor 154124 (tail 154088).
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:9
ApproachRate:9.4
SliderMultiplier:1.8
SliderTickRate:0.5
[TimingPoints]
75000,300,4,1,1,80,1,0
152681,-111.111111111111,4,1,1,85,0,0
[HitObjects]
372,314,153900,2,0,P|351:323|332:334,3,40.5,8|0|0|0,1:1|1:0|1:0|1:0,1:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 153850.0, position: (372.0, 314.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 153884.0, position: (376.4, 313.1), left: true, right: false, smoke: false },
            ReplayFrame { time: 153900.0, position: (376.4, 313.9), left: true, right: false, smoke: false },
            ReplayFrame { time: 153974.0, position: (366.1, 313.9), left: true, right: false, smoke: false },
            ReplayFrame { time: 154049.0, position: (332.2, 331.1), left: true, right: false, smoke: false },
            ReplayFrame { time: 154064.0, position: (315.8, 340.5), left: true, right: false, smoke: false },
            ReplayFrame { time: 154088.0, position: (286.8, 356.8), left: true, right: false, smoke: false },
            ReplayFrame { time: 154110.0, position: (263.1, 370.3), left: false, right: false, smoke: false },
            ReplayFrame { time: 154124.0, position: (249.6, 377.7), left: false, right: false, smoke: false },
        ];
        let e = run_map(osu, 64, true, &frames);
        assert_eq!(e.runtime[0].slider.stable_end_time, 154124.0);
        assert_eq!(e.score.get_count(HitResult::SmallTickHit), 1);
        assert_eq!(e.score.get_count(HitResult::Great), 1);
    }

    #[test]
    fn stable_slider_polyline_end_time_keeps_151725_on_4809258579_1235() {
        // Score 4809258579 slider #1235: P|172:70|162:95, 3 spans, len 36, start=151500.
        // Trimmed stable circular-arc length = 36.00000286 -> floor 151725 (tail 151689),
        // so releasing at 151689 still drops the tail.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:9
ApproachRate:9.4
SliderMultiplier:1.8
SliderTickRate:0.5
[TimingPoints]
75000,300,4,1,1,80,1,0
132600,-125,4,1,1,80,0,0
[HitObjects]
174,51,151500,6,0,P|172:70|162:95,3,36,12|4|4|4,2:1|2:3|2:3|2:3,1:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 151450.0, position: (174.0, 51.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 151491.0, position: (174.0, 51.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 151575.0, position: (162.0, 85.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 151650.0, position: (147.8, 74.3), left: false, right: true, smoke: false },
            ReplayFrame { time: 151688.0, position: (117.5, 118.5), left: false, right: true, smoke: false },
            ReplayFrame { time: 151689.0, position: (115.1, 122.1), left: false, right: false, smoke: false },
            ReplayFrame { time: 151725.0, position: (97.5, 154.0), left: false, right: false, smoke: false },
        ];
        let e = run_map(osu, 64, true, &frames);
        assert_eq!(e.runtime[0].slider.stable_end_time, 151725.0);
        assert_eq!(e.score.get_count(HitResult::SmallTickMiss), 1);
        assert_eq!(e.score.get_count(HitResult::Ok), 1);
    }

    fn run_map_with_input_block(
        osu_text: &str,
        mods_bits: u32,
        classic: bool,
        mode: InputBlockMode,
        frames: &[ReplayFrame],
    ) -> Engine {
        let map = beatmap::decode(osu_text).unwrap();
        let mods = Mods::from_legacy(mods_bits, classic).unwrap();
        let diff = crate::process::apply_difficulty_mods(map.difficulty, mods.hard_rock, mods.easy);
        let processed = crate::process::process(&map, diff, mods.classic_slider_behaviour, mods.hard_rock);
        let mut engine = Engine::new(processed, &mods);
        engine.set_input_block_mode(mode);
        engine.run(frames);
        engine
    }

    fn frame(time: f64, x: f32, y: f32, left: bool, right: bool) -> ReplayFrame {
        ReplayFrame { time, position: (x, y), left, right, smoke: false }
    }

    const FOUR_CIRCLES_MAP: &str = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:5
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,500,1,0,0:0:0:0:
200,100,1000,1,0,0:0:0:0:
300,100,1500,1,0,0:0:0:0:
400,100,2000,1,0,0:0:0:0:
";

    const TWO_CIRCLES_MAP: &str = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:5
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,500,1,0,0:0:0:0:
200,100,1000,1,0,0:0:0:0:
";

    const INTRO_CIRCLE_MAP: &str = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:5
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
";

    const BREAK_CIRCLES_MAP: &str = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:5
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[Events]
2,500,2000
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,500,1,0,0:0:0:0:
500,100,2500,1,0,0:0:0:0:
500,100,3000,1,0,0:0:0:0:
";

    #[test]
    fn al_input_alternating() {
        let frames = vec![
            frame(500.0, 100.0, 100.0, true, false),
            frame(501.0, 100.0, 100.0, false, false),
            frame(1000.0, 200.0, 100.0, false, true),
            frame(1001.0, 200.0, 100.0, false, false),
            frame(1500.0, 300.0, 100.0, true, false),
            frame(1501.0, 300.0, 100.0, false, false),
            frame(2000.0, 400.0, 100.0, false, true),
            frame(2001.0, 400.0, 100.0, false, false),
        ];
        let e = run_map_with_input_block(FOUR_CIRCLES_MAP, 0, false, InputBlockMode::Alternate, &frames);
        assert_eq!(e.score.combo, 4);
        assert!(e.blocked_presses.is_empty());
    }

    #[test]
    fn al_input_singular() {
        let frames = vec![
            frame(500.0, 100.0, 100.0, true, false),
            frame(501.0, 100.0, 100.0, false, false),
            frame(1000.0, 200.0, 100.0, true, false),
        ];
        let e = run_map_with_input_block(TWO_CIRCLES_MAP, 0, false, InputBlockMode::Alternate, &frames);
        assert_eq!(e.score.combo, 0);
        assert_eq!(e.score.highest_combo, 1);
        assert_eq!(e.blocked_presses, vec![(1000.0, Action::Left)]);
    }

    #[test]
    fn al_input_singular_at_intro() {
        let frames = vec![
            frame(500.0, 200.0, 200.0, true, false),
            frame(501.0, 200.0, 200.0, false, false),
            frame(1000.0, 100.0, 100.0, true, false),
        ];
        let e = run_map_with_input_block(INTRO_CIRCLE_MAP, 0, false, InputBlockMode::Alternate, &frames);
        assert_eq!(e.score.combo, 1);
        assert!(e.blocked_presses.is_empty());
    }

    #[test]
    fn al_input_singular_with_break() {
        for press_before_second in [false, true] {
            let mut frames = vec![
                frame(450.0, 100.0, 100.0, true, false),
                frame(451.0, 100.0, 100.0, false, false),
            ];
            if press_before_second {
                frames.push(frame(2250.0, 300.0, 100.0, true, false));
                frames.push(frame(2251.0, 300.0, 100.0, false, false));
            }
            frames.extend([
                frame(2450.0, 500.0, 100.0, true, false),
                frame(2451.0, 500.0, 100.0, false, false),
                frame(2950.0, 500.0, 100.0, true, false),
                frame(2951.0, 500.0, 100.0, false, false),
            ]);
            let e = run_map_with_input_block(BREAK_CIRCLES_MAP, 0, false, InputBlockMode::Alternate, &frames);
            assert_eq!(e.score.combo, 0, "press_before_second={press_before_second}");
            assert_eq!(e.score.highest_combo, 2, "press_before_second={press_before_second}");
            assert_eq!(e.blocked_presses, vec![(2950.0, Action::Left)], "press_before_second={press_before_second}");
        }
    }

    #[test]
    fn sg_input_singular() {
        let frames = vec![
            frame(500.0, 100.0, 100.0, true, false),
            frame(501.0, 100.0, 100.0, false, false),
            frame(1000.0, 200.0, 100.0, true, false),
        ];
        let e = run_map_with_input_block(FOUR_CIRCLES_MAP, 0, false, InputBlockMode::SingleTap, &frames);
        // Engine::run simulates through the end of the map, so circles 3 and 4
        // (1500, 2000) miss with no replay presses, dropping final combo to 0.
        assert_eq!(e.score.highest_combo, 2);
        assert_eq!(e.score.get_count(HitResult::Great), 2);
        assert_eq!(e.score.get_count(HitResult::Miss), 2);
        assert!(e.blocked_presses.is_empty());
    }

    #[test]
    fn sg_input_alternating() {
        let frames = vec![
            frame(500.0, 100.0, 100.0, true, false),
            frame(501.0, 100.0, 100.0, false, false),
            frame(1000.0, 200.0, 100.0, false, true),
            frame(1001.0, 200.0, 100.0, false, false),
            frame(1500.0, 300.0, 100.0, true, false),
            frame(1501.0, 300.0, 100.0, false, false),
            frame(2000.0, 400.0, 100.0, false, true),
            frame(2001.0, 400.0, 100.0, false, false),
        ];
        let e = run_map_with_input_block(TWO_CIRCLES_MAP, 0, false, InputBlockMode::SingleTap, &frames);
        assert_eq!(e.score.combo, 0);
        assert_eq!(e.score.highest_combo, 1);
        assert!(e.blocked_presses.contains(&(1000.0, Action::Right)));
        assert!(e.blocked_presses.contains(&(2000.0, Action::Right)));
    }

    #[test]
    fn sg_input_alternating_at_intro() {
        let frames = vec![
            frame(500.0, 200.0, 200.0, true, false),
            frame(501.0, 200.0, 200.0, false, false),
            frame(1000.0, 100.0, 100.0, false, true),
        ];
        let e = run_map_with_input_block(INTRO_CIRCLE_MAP, 0, false, InputBlockMode::SingleTap, &frames);
        assert_eq!(e.score.combo, 1);
        assert!(e.blocked_presses.is_empty());
    }

    #[test]
    fn sg_input_alternating_with_break() {
        let frames = vec![
            frame(500.0, 100.0, 100.0, true, false),
            frame(501.0, 100.0, 100.0, false, false),
            frame(2250.0, 300.0, 100.0, false, true),
            frame(2251.0, 300.0, 100.0, false, false),
            frame(2500.0, 500.0, 100.0, true, false),
            frame(2501.0, 500.0, 100.0, false, false),
            frame(3000.0, 500.0, 100.0, false, true),
            frame(3001.0, 500.0, 100.0, false, false),
        ];
        let e = run_map_with_input_block(BREAK_CIRCLES_MAP, 0, false, InputBlockMode::SingleTap, &frames);
        assert_eq!(e.score.combo, 0);
        assert_eq!(e.score.highest_combo, 2);
        assert_eq!(e.blocked_presses, vec![(3000.0, Action::Right)]);
    }

    #[test]
    fn al_slider_empty_hit_windows_and_blocked_key_still_tracks() {
        // OD 5 => circle meh window is ~149.5ms, so t=900 would be inside gameplay
        // for a circle at 1000, but sliders use HitWindows.Empty (0ms), keeping
        // t=900 inside the intro non-gameplay period (-inf, 999].
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:5
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|240:100,1,140
";
        let frames = vec![
            frame(900.0, 100.0, 100.0, true, false),
            frame(901.0, 100.0, 100.0, false, false),
            frame(1000.0, 100.0, 100.0, true, false),
            frame(1050.0, 114.0, 100.0, false, false),
            frame(1060.0, 117.0, 100.0, true, false),
            frame(1500.0, 240.0, 100.0, true, false),
            frame(1501.0, 240.0, 100.0, false, false),
        ];
        let e = run_map_with_input_block(osu, 0, false, InputBlockMode::Alternate, &frames);
        // Press at 900 was in intro (untracked); head press at 1000 succeeded;
        // re-press at 1060 was blocked, yet self.pressed kept Action::Left held
        // so the slider stayed tracked and hit its tail.
        assert_eq!(e.blocked_presses, vec![(1060.0, Action::Left)]);
        assert_eq!(e.score.get_count(HitResult::SliderTailHit), 1);
    }

    #[test]
    fn al_sg_ignored_in_classic_and_relax() {
        let frames = vec![
            frame(500.0, 100.0, 100.0, true, false),
            frame(501.0, 100.0, 100.0, false, false),
            frame(1000.0, 200.0, 100.0, true, false),
        ];
        let classic_e = run_map_with_input_block(TWO_CIRCLES_MAP, 0, true, InputBlockMode::Alternate, &frames);
        assert_eq!(classic_e.score.combo, 2);
        assert!(classic_e.blocked_presses.is_empty());

        let relax_e = run_map_with_input_block(TWO_CIRCLES_MAP, crate::mods::legacy_bits::RELAX, false, InputBlockMode::Alternate, &frames);
        assert!(relax_e.blocked_presses.is_empty());
    }

    #[test]
    fn stable_keeps_mid_replay_negative_delta_press_frame() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.9
SliderTickRate:1
[TimingPoints]
0,300,4,1,0,100,1,0
[HitObjects]
171,158,199512,1,0,0:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 199513.0, position: (160.0, 170.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 199512.0, position: (169.0, 174.67), left: true, right: false, smoke: false },
            ReplayFrame { time: 199531.0, position: (201.33, 183.33), left: true, right: false, smoke: false },
        ];
        let e = run_map(osu, 0, true, &frames);
        assert_eq!(e.score.get_count(HitResult::Great), 1);
        assert_eq!(e.score.get_count(HitResult::Miss), 0);
        assert_eq!(e.score.highest_combo, 1);
    }

    #[test]
    fn stable_slider_x87_precision_matches_real_end_times() {
        let cases = [
            (
                2.0,
                "0,500,4,2,1,60,1,0\n172957,-66.6666666666667,4,2,1,90,0,1",
                "417,337,173707,2,0,L|366:283,1,75.0000028610231,10|0,0:2|0:0,0:0:0:0:",
                64 | 2 | 8,
                173831.0,
            ),
            (
                1.7,
                "0,400,4,2,1,60,1,0\n18000,-111.111111111111,4,2,1,60,0,0",
                "235,188,18592,2,0,L|228:124,1,38.2499988327027,2|0,0:3|0:0,0:0:0:0:",
                64,
                18691.0,
            ),
            (
                2.1,
                "0,285.714285714286,4,2,1,60,1,0\n20000,-166.666666666667,4,2,1,60,0,0",
                "505,269,23491,6,0,B|476:263|461:244|461:244|447:263|417:269|417:269|396:253|372:255|372:255|345:274|306:259,1,220.499993270874,10|0,2:0|0:0,0:0:0:0:",
                0,
                23990.0,
            ),
            (
                1.6,
                "38,333.333333333334,4,2,1,60,1,0\n55704,-99.9999999999999,4,2,1,70,0,1",
                "479,292,60704,2,0,P|487:320|489:353,3,40,10|0|0|0,2:0|2:0|2:0|2:0,2:0:0:0:",
                64 | 8,
                60953.0,
            ),
        ];
        for (sm, tps, obj, mods_bits, want_end) in cases {
            let osu = format!(
                "osu file format v14\n[General]\nMode: 0\n[Difficulty]\nHPDrainRate:5\nCircleSize:4\nOverallDifficulty:8\nApproachRate:9\nSliderMultiplier:{sm}\nSliderTickRate:1\n[TimingPoints]\n{tps}\n[HitObjects]\n{obj}\n"
            );
            let e = run_map(&osu, mods_bits, true, &[]);
            assert_eq!(e.runtime[0].slider.stable_end_time, want_end, "obj={obj}");
        }
    }

    #[test]
    fn stable_slider_tail_score_time_decouples_from_end_time_on_7609306894_64() {
        // Score 7609306894 obj[64]: segment-accumulated EndTime floors to 43437,
        // while float32(scoringLengthTotal) / velocity floors to 43436 (tail at 43400).
        // Player releases at 43402, so the tail must hit at 43400 while body settles at 43437.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.9
SliderTickRate:1
[TimingPoints]
0,300,4,2,1,60,1,0
40000,-90.9090909090909,4,2,1,60,0,0
[HitObjects]
81,0,43362,2,0,P|72:23|49:39,1,52.2500015945435,10|0,0:0|0:0,0:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 43347.0, position: (103.0, 13.33), left: false, right: false, smoke: false },
            ReplayFrame { time: 43350.0, position: (102.67, 13.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 43362.0, position: (101.33, 12.67), left: true, right: false, smoke: false },
            ReplayFrame { time: 43381.0, position: (95.0, 15.33), left: true, right: false, smoke: false },
            ReplayFrame { time: 43397.0, position: (83.67, 26.33), left: true, right: false, smoke: false },
            ReplayFrame { time: 43400.0, position: (83.0, 28.33), left: true, right: false, smoke: false },
            ReplayFrame { time: 43402.0, position: (79.0, 35.67), left: false, right: false, smoke: false },
            ReplayFrame { time: 43437.0, position: (53.0, 92.0), left: false, right: false, smoke: false },
        ];
        let e = run_map(osu, 0, true, &frames);
        assert_eq!(e.runtime[0].slider.stable_end_time, 43437.0);
        assert_eq!(e.runtime[0].slider.stable_tail_end_time, 43436.0);
        assert_eq!(e.score.get_count(HitResult::SmallTickHit), 1);
        assert_eq!(e.score.get_count(HitResult::Great), 1);
        assert_eq!(e.score.highest_combo, 2);
    }

    #[test]
    fn stable_slider_score_path_linear_late_entry_6891948660_258() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5.7
CircleSize:4.2
OverallDifficulty:8
ApproachRate:9.2
SliderMultiplier:1.69
SliderTickRate:1
[TimingPoints]
1551,333.333333333333,4,2,1,40,1,0
64217,-86.9565217391304,4,2,1,80,0,0
[HitObjects]
162,222,64717,2,0,L|172:119,1,97.1750018534661,2|0,0:0|0:0,0:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 64715.0, position: (169.0, 227.5), left: false, right: false, smoke: false },
            ReplayFrame { time: 64743.0, position: (174.4, 237.4), left: false, right: false, smoke: false },
            ReplayFrame { time: 64749.0, position: (174.4, 237.4), left: true, right: false, smoke: false },
            ReplayFrame { time: 64769.0, position: (175.3, 241.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 64792.0, position: (175.3, 241.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 64817.0, position: (175.3, 222.1), left: true, right: false, smoke: false },
            ReplayFrame { time: 64844.0, position: (178.0, 195.1), left: true, right: false, smoke: false },
            ReplayFrame { time: 64867.0, position: (183.4, 172.6), left: true, right: false, smoke: false },
            ReplayFrame { time: 64884.0, position: (186.1, 167.2), left: true, right: false, smoke: false },
            ReplayFrame { time: 64893.0, position: (188.8, 165.4), left: true, right: false, smoke: false },
            ReplayFrame { time: 64919.0, position: (194.2, 165.4), left: true, right: false, smoke: false },
        ];
        let e = run_map(osu, 64 | 8, true, &frames);
        assert_eq!(e.score.get_count(HitResult::Great), 0);
        assert_eq!(e.score.get_count(HitResult::Ok), 1);
        assert_eq!(e.score.get_count(HitResult::SmallTickHit), 0);
        assert_eq!(e.score.highest_combo, 1);
    }

    #[test]
    fn stable_slider_score_path_cirarc_late_entry_4534003627_856() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:6
CircleSize:4
OverallDifficulty:9.5
ApproachRate:9.6
SliderMultiplier:1.9
SliderTickRate:1
[TimingPoints]
5541,300,4,2,5,60,1,0
172041,-66.6666666666667,4,2,5,60,0,0
[HitObjects]
201,359,172191,2,0,P|179:331|175:296,1,71.2500027179719,8|8,0:0|0:0,0:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 172188.0, position: (230.3474, 348.3664), left: false, right: false, smoke: false },
            ReplayFrame { time: 172204.0, position: (214.7073, 356.8665), left: false, right: false, smoke: false },
            ReplayFrame { time: 172219.0, position: (215.7273, 355.8465), left: false, right: true, smoke: false },
            ReplayFrame { time: 172221.0, position: (216.4073, 355.1665), left: false, right: true, smoke: false },
            ReplayFrame { time: 172238.0, position: (220.1474, 349.0464), left: false, right: true, smoke: false },
            ReplayFrame { time: 172255.0, position: (224.5675, 335.1062), left: false, right: true, smoke: false },
            ReplayFrame { time: 172266.0, position: (227.6276, 319.8062), left: false, right: true, smoke: false },
            ReplayFrame { time: 172271.0, position: (230.0076, 309.2662), left: false, right: true, smoke: false },
            ReplayFrame { time: 172288.0, position: (242.9278, 270.5062), left: false, right: true, smoke: false },
            ReplayFrame { time: 172305.0, position: (266.7278, 208.6263), left: false, right: true, smoke: false },
            ReplayFrame { time: 172307.0, position: (271.8278, 197.4063), left: false, right: false, smoke: false },
        ];
        let e = run_map(osu, 0, true, &frames);
        assert_eq!(e.score.get_count(HitResult::Great), 0);
        assert_eq!(e.score.get_count(HitResult::Ok), 1);
        assert_eq!(e.score.get_count(HitResult::SmallTickHit), 0);
        assert_eq!(e.score.highest_combo, 1);
    }

    #[test]
    fn stable_slider_score_path_bezier_follow_break_980149958_150() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5.5
CircleSize:4.2
OverallDifficulty:9.6
ApproachRate:9.4
SliderMultiplier:1.8
SliderTickRate:1
[TimingPoints]
83,342.857142857143,4,2,2,60,1,0
74997,-57.1428571428571,4,2,2,90,0,1
[HitObjects]
116,283,74997,2,0,B|6:302|6:302|24:256,1,157.500001502037,2|8,0:0|3:0,0:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 74996.0, position: (121.3249, 290.1865), left: false, right: false, smoke: false },
            ReplayFrame { time: 75010.0, position: (118.2449, 291.7265), left: false, right: true, smoke: false },
            ReplayFrame { time: 75013.0, position: (118.2449, 291.7265), left: false, right: true, smoke: false },
            ReplayFrame { time: 75029.0, position: (115.1649, 292.4966), left: false, right: true, smoke: false },
            ReplayFrame { time: 75046.0, position: (110.5449, 293.2666), left: false, right: true, smoke: false },
            ReplayFrame { time: 75062.0, position: (105.1549, 294.0366), left: false, right: true, smoke: false },
            ReplayFrame { time: 75079.0, position: (98.9949, 294.8066), left: false, right: true, smoke: false },
            ReplayFrame { time: 75096.0, position: (95.1449, 295.5766), left: false, right: true, smoke: false },
            ReplayFrame { time: 75112.0, position: (94.3749, 295.5766), left: false, right: true, smoke: false },
            ReplayFrame { time: 75115.0, position: (94.3749, 295.5766), left: false, right: true, smoke: false },
            ReplayFrame { time: 75129.0, position: (93.6049, 291.7265), left: false, right: true, smoke: false },
            ReplayFrame { time: 75146.0, position: (94.3749, 279.4064), left: false, right: true, smoke: false },
            ReplayFrame { time: 75164.0, position: (99.7649, 256.3064), left: false, right: true, smoke: false },
            ReplayFrame { time: 75168.0, position: (102.0749, 248.6064), left: false, right: true, smoke: false },
            ReplayFrame { time: 75179.0, position: (110.5449, 228.5864), left: false, right: true, smoke: false },
            ReplayFrame { time: 75197.0, position: (129.0249, 187.7765), left: false, right: true, smoke: false },
            ReplayFrame { time: 75206.0, position: (139.8049, 163.9065), left: false, right: false, smoke: false },
            ReplayFrame { time: 75213.0, position: (148.2749, 146.1965), left: false, right: false, smoke: false },
        ];
        let e = run_map(osu, 0, true, &frames);
        assert_eq!(e.score.get_count(HitResult::Great), 0);
        assert_eq!(e.score.get_count(HitResult::Ok), 1);
        assert_eq!(e.score.get_count(HitResult::SmallTickHit), 0);
        assert_eq!(e.score.highest_combo, 1);
    }

    #[test]
    fn stable_slider_score_path_hard_rock_and_reverse_span() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1
SliderTickRate:1
[TimingPoints]
0,1000,4,2,1,60,1,0
[HitObjects]
100,100,1000,2,0,L|200:100,2,100,0|0|0,0:0|0:0|0:0,0:0:0:0:
";
        let e = run_map(osu, 16, true, &[]);
        let sp = &e.runtime[0].slider.stable_score_path;
        let r = e.stable_radius;
        let p_fwd = crate::stable_slider::stable_score_path_position(sp, 1250.0, true, 0, r).unwrap();
        assert!((p_fwd.x - 125.0).abs() < 1e-4);
        assert!((p_fwd.y - 284.0).abs() < 1e-4);
        let p_rev = crate::stable_slider::stable_score_path_position(sp, 2250.0, true, 0, r).unwrap();
        assert!((p_rev.x - 175.0).abs() < 1e-4);
        assert!((p_rev.y - 284.0).abs() < 1e-4);
        let p_stack = crate::stable_slider::stable_score_path_position(sp, 2250.0, true, 2, r).unwrap();
        let off = 2.0 * r / 10.0;
        assert!((p_stack.x - (175.0 - off)).abs() < 1e-4);
        assert!((p_stack.y - (284.0 - off)).abs() < 1e-4);
    }

    #[test]
    fn lazer_slider_exact_tail_event_time_hits_7122771058_236() {
        // Score 7122771058 obj[236]: GetPrecisionAdjustedBeatLength yields
        // end_time ≈ 59164.000009, tail_open ≈ 59128.000009. Keyframe 59128 is
        // inside the follow circle (+1.09px), while 59129 is already outside.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:6
CircleSize:4
OverallDifficulty:9
ApproachRate:9.6
SliderMultiplier:1.77
SliderTickRate:1
[TimingPoints]
1264,300,4,2,1,50,1,0
58864,-95.2380952380952,4,2,2,85,0,1
[HitObjects]
488,212,58864,6,0,P|504:121|471:36,1,185.85,14|0,3:2|3:0,0:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 58848.0, position: (463.0, 220.66667), left: false, right: false, smoke: false },
            ReplayFrame { time: 58858.0, position: (463.0, 220.66667), left: true, right: false, smoke: false },
            ReplayFrame { time: 58876.0, position: (463.6667, 218.66667), left: true, right: false, smoke: false },
            ReplayFrame { time: 58892.0, position: (465.6667, 210.33333), left: true, right: false, smoke: false },
            ReplayFrame { time: 58909.0, position: (472.0, 198.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 58926.0, position: (480.6667, 183.33333), left: true, right: false, smoke: false },
            ReplayFrame { time: 58943.0, position: (486.3333, 170.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 58960.0, position: (488.6667, 154.33334), left: true, right: false, smoke: false },
            ReplayFrame { time: 58978.0, position: (488.6667, 136.66667), left: true, right: false, smoke: false },
            ReplayFrame { time: 58995.0, position: (487.6667, 118.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 59012.0, position: (486.6667, 101.33334), left: true, right: false, smoke: false },
            ReplayFrame { time: 59029.0, position: (482.6667, 81.33334), left: true, right: false, smoke: false },
            ReplayFrame { time: 59046.0, position: (476.3333, 65.66667), left: true, right: false, smoke: false },
            ReplayFrame { time: 59063.0, position: (466.0, 50.333344), left: true, right: false, smoke: false },
            ReplayFrame { time: 59080.0, position: (453.3333, 42.000008), left: true, right: false, smoke: false },
            ReplayFrame { time: 59097.0, position: (435.0, 39.66668), left: true, right: false, smoke: false },
            ReplayFrame { time: 59115.0, position: (415.0, 48.66668), left: true, right: false, smoke: false },
            ReplayFrame { time: 59128.0, position: (397.3333, 65.66667), left: true, right: false, smoke: false },
            ReplayFrame { time: 59145.0, position: (369.0, 99.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 59162.0, position: (337.0, 138.33334), left: true, right: false, smoke: false },
            ReplayFrame { time: 59165.0, position: (333.33334, 142.66667), left: true, right: false, smoke: false },
            ReplayFrame { time: 59181.0, position: (305.6667, 178.0), left: true, right: false, smoke: false },
        ];
        let e = run_map(osu, 0, false, &frames);
        assert_eq!(e.score.get_count(HitResult::SliderTailHit), 1);
        assert_eq!(e.score.get_count(HitResult::Great), 1);
        assert_eq!(e.score.highest_combo, 2);
    }

    #[test]
    fn lazer_zero_delta_tap_and_release_preserves_held_tick() {
        // Ultra-short slider: duration = 30ms (end = 1030, tail_leniency opens at 994).
        // A same-timestamp `0 -> Left -> 0` tap-and-release at t=1000 must run
        // tick_objects while Left is held so the tail hits before releasing.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:9
ApproachRate:9.5
SliderMultiplier:1
SliderTickRate:1
[TimingPoints]
0,1000,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|103:100,1,3
";
        let frames = vec![
            ReplayFrame { time: 995.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1050.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
        ];
        let e = run_map(osu, 0, false, &frames);
        assert_eq!(e.score.get_count(HitResult::Great), 1);
        assert_eq!(e.score.get_count(HitResult::SliderTailHit), 1);
        assert_eq!(e.score.highest_combo, 2);
    }

    fn make_engine_with_version(
        osu_text: &str,
        mods_bits: u32,
        classic: bool,
        version: i32,
    ) -> Engine {
        let map = beatmap::decode(osu_text).unwrap();
        let mods = Mods::from_legacy(mods_bits, classic).unwrap();
        let diff = crate::process::apply_difficulty_mods(map.difficulty, mods.hard_rock, mods.easy);
        let processed = crate::process::process(&map, diff, mods.classic_slider_behaviour, mods.hard_rock);
        let mut engine = Engine::new(processed, &mods);
        engine.set_base_difficulty(map.difficulty.hp, map.difficulty.od, map.difficulty.cs);
        engine.set_legacy_replay_version(version);
        engine
    }

    fn run_map_with_version(
        osu_text: &str,
        mods_bits: u32,
        classic: bool,
        version: i32,
        frames: &[ReplayFrame],
    ) -> Engine {
        let mut engine = make_engine_with_version(osu_text, mods_bits, classic, version);
        engine.run(frames);
        engine
    }

    #[test]
    fn stable_2015_notelock_uses_start_plus_hit50_and_start_time() {
        // Slider 0: 1000..2000 (OD8 Hit50 = 120ms -> Hit50 expires at 1120).
        // Circle 1: start 1500 (inside Slider 0's duration 1000..2000, AFTER 1120).
        // Under modern stable (`end_time + 3 < next.start_time` -> 2003 < 1500 false),
        // wait: for modern stable, Slider 0's `end_time` (2000) is > Circle 1's start (1500),
        // whereas a click at t=1150 on Circle 1 when Slider 0 is unjudged:
        // - Under 2015 notelock: Slider 0 has `1000 + 120 = 1120 <= 1150`, so Slider 0 does NOT lock Circle 1!
        // - Under modern stable (when Slider 0 ends at 1400 < 1497): Slider 0 DOES lock Circle 1 at t=1150.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|212:100,1,112
300,100,1500,1,0,0:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 500.0, position: (300.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1150.0, position: (300.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1200.0, position: (300.0, 100.0), left: false, right: false, smoke: false },
        ];
        let e_2015 = run_map_with_version(osu, 0, true, 20150101, &frames);
        let c_2015 = e_2015.timeline.iter().find(|e| e.label == "circle").unwrap();
        assert_eq!(c_2015.time, 1150.0, "2015 notelock must allow hitting Circle 1 once Slider 0 passes StartTime+Hit50");
        assert!(e_2015.shakes.is_empty());

        let e_modern = run_map_with_version(osu, 0, true, 20200101, &frames);
        assert!(!e_modern.shakes.is_empty(), "modern stable locks Circle 1 until Slider 0 finishes");
    }

    #[test]
    fn stable_2015_same_frame_double_tap_hits_single_object() {
        // Two circles at the same position (100, 100): t=1000 and t=1010.
        // Same-frame L+R press at t=1000 hits Circle 0 only under 2015 (single click dispatched),
        // whereas modern stable consumes Left on Circle 0 and Right on Circle 1.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
100,100,1010,1,0,0:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: true, smoke: false },
            ReplayFrame { time: 1020.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
        ];
        let e_2015 = run_map_with_version(osu, 0, true, 20150101, &frames);
        let c0 = e_2015.timeline.iter().find(|e| e.object_index == 0).unwrap();
        let c1 = e_2015.timeline.iter().find(|e| e.object_index == 1).unwrap();
        assert_eq!(c0.result, HitResult::Great);
        assert_eq!(c1.result, HitResult::Miss, "2015 must only hit one object per frame on L+R");

        let e_modern = run_map_with_version(osu, 0, true, 20200101, &frames);
        let m0 = e_modern.timeline.iter().find(|e| e.object_index == 0).unwrap();
        let m1 = e_modern.timeline.iter().find(|e| e.object_index == 1).unwrap();
        assert_eq!(m0.result, HitResult::Great);
        assert_eq!(m1.result, HitResult::Great);
    }

    #[test]
    fn stable_2015_slider_head_absorbs_click_while_within_hit50() {
        // Slider 0 at (100, 100), t=1000..1500. Circle 1 stacked at (100, 100), t=1050.
        // Click 1 at t=1000 hits Slider 0 head.
        // Click 2 at t=1050 (within Slider 0's StartTime+Hit50=1120) must be absorbed by
        // the hovered Slider 0 under 2015 (`#4h.#3h::#KR`), causing Circle 1 to miss.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|240:100,1,140
100,100,1050,1,0,0:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1020.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1050.0, position: (100.0, 100.0), left: false, right: true, smoke: false },
            ReplayFrame { time: 1080.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
        ];
        let e_2015 = run_map_with_version(osu, 0, true, 20150101, &frames);
        let h0 = e_2015.timeline.iter().find(|e| e.object_index == 0 && e.label == "head").unwrap();
        let c1 = e_2015.timeline.iter().find(|e| e.object_index == 1 && e.label == "circle").unwrap();
        assert_eq!(h0.result, HitResult::LargeTickHit);
        assert_eq!(c1.result, HitResult::Miss, "2015 must absorb click on already-hit slider head within Hit50");
    }

    #[test]
    fn stable_2015_spinner_strict_end_time_and_legacy_scoring() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
256,192,1000,12,0,4000
";
        let mut frames = vec![ReplayFrame {
            time: 980.0,
            position: (306.0, 192.0),
            left: false,
            right: false,
            smoke: false,
        }];
        let mut t = 1000.0;
        let mut angle = 0.0f64;
        while t <= 4000.0 {
            angle += 0.72;
            let x = 256.0 + 60.0 * angle.cos() as f32;
            let y = 192.0 + 60.0 * angle.sin() as f32;
            frames.push(ReplayFrame { time: t, position: (x, y), left: true, right: false, smoke: false });
            t += 16.0;
        }
        // Directly verify via tick_stable_frame that at t == 4000 (EndTime) the
        // 2015 spinner has NOT settled yet, and at t == 4001 (t > EndTime) it settles.
        let map = beatmap::decode(osu).unwrap();
        let mods = Mods::from_legacy(0, true).unwrap();
        let diff = crate::process::apply_difficulty_mods(map.difficulty, false, false);
        let processed = crate::process::process(&map, diff, true, false);
        let mut e = Engine::new(processed, &mods);
        e.set_base_difficulty(map.difficulty.hp, map.difficulty.od, map.difficulty.cs);
        e.set_legacy_replay_version(20150101);
        for f in &frames {
            e.tick_stable_frame(f.time, Vec2::new(f.position.0, f.position.1), f.left, f.right);
        }
        assert!(!e.runtime[0].judged, "2015 spinner must not settle at t == EndTime (strict t > end_i)");
        e.tick_stable_frame(4001.0, Vec2::new(256.0, 192.0), false, false);
        assert!(e.runtime[0].judged, "2015 spinner must settle at t > EndTime");
        let spin = e.timeline.iter().find(|ev| ev.label == "spinner").unwrap();
        assert_eq!(spin.result, HitResult::Great);
        let health = e.build_health();
        assert!(health.spinner_ranges.is_empty(), "pre-20190510 keeps full passive drain during spinners");

        // Verify dt-based physics does not over-count sub-16ms frames and legacy
        // thresholds apply (req+2/req+1/req, no req==0 auto-300).
        let short_osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
256,192,1000,12,0,1100
";
        let short_map = beatmap::decode(short_osu).unwrap();
        let short_proc = crate::process::process(&short_map, short_map.difficulty, true, false);
        let mut e_old = Engine::new(short_proc, &mods);
        e_old.set_base_difficulty(short_map.difficulty.hp, short_map.difficulty.od, short_map.difficulty.cs);
        e_old.set_legacy_replay_version(20180101);
        assert_eq!(e_old.runtime[0].spinner.as_ref().unwrap().stable_requirement, 0);
        // With 0 spins on a req==0 spinner, old_spinner_scoring gives Meh (req=0 -> req_great=2, req_ok=1, req_meh=0).
        // Legacy spinners settle strictly at `t_i > end_i` across 2015+ eras.
        e_old.tick_stable_frame(1100.0, Vec2::new(256.0, 192.0), false, false);
        assert!(!e_old.runtime[0].judged, "stable spinner must not settle at t == EndTime");
        e_old.tick_stable_frame(1101.0, Vec2::new(256.0, 192.0), false, false);
        let short_spin = e_old.timeline.iter().find(|ev| ev.label == "spinner").unwrap();
        assert_eq!(short_spin.result, HitResult::Meh, "pre-20190510 must not auto-300 a req==0 spinner");

        // Sub-16ms dense frames should produce comparable rotation to 16ms frames (dt-based).
        let make_dense = |step: f64| {
            let mut fs = vec![ReplayFrame { time: 980.0, position: (316.0, 192.0), left: false, right: false, smoke: false }];
            let mut ft = 1000.0;
            let mut a = 0.0f64;
            while ft <= 4000.0 {
                a += 0.72 * (step / 16.0);
                fs.push(ReplayFrame {
                    time: ft,
                    position: (256.0 + 60.0 * a.cos() as f32, 192.0 + 60.0 * a.sin() as f32),
                    left: true,
                    right: false,
                    smoke: false,
                });
                ft += step;
            }
            fs
        };
        let e16 = run_map_with_version(osu, 0, true, 20150101, &make_dense(16.0));
        let e4 = run_map_with_version(osu, 0, true, 20150101, &make_dense(4.0));
        let b16 = e16.score.get_count(HitResult::LargeBonus) + e16.score.get_count(HitResult::SmallBonus);
        let b4 = e4.score.get_count(HitResult::LargeBonus) + e4.score.get_count(HitResult::SmallBonus);
        assert!(b4 <= b16 + 2, "sub-16ms frames must not drastically over-count spins: b4={b4}, b16={b16}");
    }

    #[test]
    fn stable_score_multiplier_v1_fractional_f32_to_f64_boundary() {
        let mut hos = String::new();
        for i in 0..222 {
            hos.push_str(&format!("100,100,{},1,0,0:0:0:0:\n", 1000 + i * 240));
        }
        let osu = format!(
            "osu file format v14\n\
             [General]\nMode: 0\n\
             [Difficulty]\nHPDrainRate:5.4\nCircleSize:3.8\nOverallDifficulty:9\nApproachRate:9.2\n\
             [TimingPoints]\n0,500,4,1,0,100,1,0\n\
             [HitObjects]\n{hos}"
        );
        let map = beatmap::decode(&osu).unwrap();
        let mods = Mods::from_legacy(0, true).unwrap();
        let processed = crate::process::process(&map, map.difficulty, true, false);
        let mut e = Engine::new(processed, &mods);
        e.set_base_difficulty(map.difficulty.hp, map.difficulty.od, map.difficulty.cs);
        assert_eq!(e.score_multiplier_v1(), 5.0);
    }

    #[test]
    fn stable_20151228_web_placeholder_uses_timestamp_for_era() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
100,100,1010,1,0,0:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 990.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1005.0, position: (100.0, 100.0), left: true, right: true, smoke: false },
        ];
        let map = beatmap::decode(osu).unwrap();
        let mods = Mods::from_legacy(0, true).unwrap();

        // 2018 timestamp with web-API placeholder 20151228 -> modern double-tap + old_spinner_scoring
        let processed_2018 = crate::process::process(&map, map.difficulty, true, false);
        let mut e_2018 = Engine::new(processed_2018, &mods);
        e_2018.set_legacy_replay_info(20151228, 636_656_832_000_000_000);
        assert_eq!(e_2018.effective_legacy_version(), 20180627);
        assert!(!e_2018.old_stable_2015);
        assert!(e_2018.old_spinner_scoring);
        assert!(e_2018.old_post_handling);
        e_2018.run(&frames);
        assert_eq!(e_2018.score.get_count(HitResult::Great), 2, "2018 replay must allow same-frame L+R double-tap");

        // 2015 timestamp with 20151228 -> old_stable_2015 + old_spinner_scoring
        let processed_2015 = crate::process::process(&map, map.difficulty, true, false);
        let mut e_2015 = Engine::new(processed_2015, &mods);
        e_2015.set_legacy_replay_info(20151228, 635_700_000_000_000_000);
        assert!(e_2015.effective_legacy_version() < 20160101);
        assert!(e_2015.old_stable_2015);
        assert!(e_2015.old_spinner_scoring);
        assert!(!e_2015.old_post_handling);
        e_2015.run(&frames);
        assert_eq!(e_2015.score.get_count(HitResult::Great), 1, "2015 replay processes single click per frame");
    }

    #[test]
    fn stable_effective_legacy_version_resolution() {
        assert_eq!(dotnet_ticks_to_yyyymmdd(0), 10101);
        assert_eq!(dotnet_ticks_to_yyyymmdd(621_355_968_000_000_000), 19700101);
        assert_eq!(dotnet_ticks_to_yyyymmdd(635_871_168_000_000_000), 20151231);
        assert_eq!(dotnet_ticks_to_yyyymmdd(635_872_032_000_000_000), 20160101);
        assert_eq!(dotnet_ticks_to_yyyymmdd(635_923_008_000_000_000), 20160229);
        assert_eq!(dotnet_ticks_to_yyyymmdd(636_926_976_000_000_000), 20190506);
        assert_eq!(dotnet_ticks_to_yyyymmdd(636_930_432_000_000_000), 20190510);

        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
";
        let map = beatmap::decode(osu).unwrap();
        let mods_classic = Mods::from_legacy(0, true).unwrap();
        let make_engine = |version: i32, ticks: u64, classic: bool| {
            let mods = if classic {
                mods_classic.clone()
            } else {
                Mods::from_legacy(0, false).unwrap()
            };
            let proc = crate::process::process(&map, map.difficulty, classic, false);
            let mut e = Engine::new(proc, &mods);
            e.set_legacy_replay_info(version, ticks);
            e
        };

        // 20151228 + 2019-05-07 -> 20190507: modern post handling, still old spinner scoring.
        let e_20190507 = make_engine(20151228, 636_927_840_000_000_000, true);
        assert_eq!(e_20190507.effective_legacy_version(), 20190507);
        assert!(!e_20190507.old_stable_2015);
        assert!(!e_20190507.old_post_handling);
        assert!(e_20190507.old_spinner_scoring);

        // 20151228 + 0 ticks -> stays 20151228 (old_stable_2015 + old_spinner_scoring).
        let e_no_ts = make_engine(20151228, 0, true);
        assert_eq!(e_no_ts.effective_legacy_version(), 20151228);
        assert!(e_no_ts.old_stable_2015);
        assert!(!e_no_ts.old_post_handling);
        assert!(e_no_ts.old_spinner_scoring);

        // Real modern client version ignores a skewed PC clock timestamp.
        let e_modern = make_engine(20240513, 636_656_832_000_000_000, true);
        assert_eq!(e_modern.effective_legacy_version(), 20240513);
        assert!(!e_modern.old_stable_2015);
        assert!(!e_modern.old_post_handling);
        assert!(!e_modern.old_spinner_scoring);

        // Non-legacy lazer replay ignores legacy version and timestamp completely.
        let e_lazer = make_engine(20151228, 635_700_000_000_000_000, false);
        assert_eq!(e_lazer.effective_legacy_version(), 0);
        assert!(!e_lazer.old_stable_2015);
        assert!(!e_lazer.old_post_handling);
        assert!(!e_lazer.old_spinner_scoring);
    }

    #[test]
    fn stable_2015_bezier_v9_vs_v10_and_linear_subdivision() {
        let make_bezier = |ver: i32| {
            format!(
                "osu file format v{ver}\n\
                 [General]\nMode: 0\n\
                 [Difficulty]\nHPDrainRate:5\nCircleSize:4\nOverallDifficulty:8\nApproachRate:9\nSliderMultiplier:1.4\nSliderTickRate:1\n\
                 [TimingPoints]\n0,500,4,1,0,100,1,0\n\
                 [HitObjects]\n100,100,1000,2,0,B|200:50|300:150,1,300\n"
            )
        };
        let m9 = beatmap::decode(&make_bezier(9)).unwrap();
        let m10 = beatmap::decode(&make_bezier(10)).unwrap();
        let p9 = crate::process::process(&m9, m9.difficulty, true, false);
        let p10 = crate::process::process(&m10, m10.difficulty, true, false);

        let (path9, vel9, sc9) = match &p9.objects[0].kind {
            ProcKind::Slider { path, velocity, span_count, .. } => (path, *velocity, *span_count),
            _ => unreachable!(),
        };
        let (path10, vel10, sc10) = match &p10.objects[0].kind {
            ProcKind::Slider { path, velocity, span_count, .. } => (path, *velocity, *span_count),
            _ => unreachable!(),
        };
        let t9 = crate::stable_slider::compute_stable_slider_timing_2015(
            1000.0, p9.objects[0].position, path9, vel9, sc9, false, 9, 140.0, p9.objects[0].end_time,
        );
        let t10 = crate::stable_slider::compute_stable_slider_timing_2015(
            1000.0, p10.objects[0].position, path10, vel10, sc10, false, 10, 140.0, p10.objects[0].end_time,
        );
        assert_eq!(t9.score_path.len(), 149, "v9 bezier has off-by-one segment count (0..num)");
        assert_eq!(t10.score_path.len(), 150, "v10 bezier uses inclusive 0..=num");
        assert!(!t10.tick_times.is_empty());

        // Linear slider subdivision uses 10px steps (`dst / 10`).
        let lin_osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,2,0,L|200:100,1,100
";
        let ml = beatmap::decode(lin_osu).unwrap();
        let pl = crate::process::process(&ml, ml.difficulty, true, false);
        let (lpath, lvel, lsc) = match &pl.objects[0].kind {
            ProcKind::Slider { path, velocity, span_count, .. } => (path, *velocity, *span_count),
            _ => unreachable!(),
        };
        let tl = crate::stable_slider::compute_stable_slider_timing_2015(
            1000.0, pl.objects[0].position, lpath, lvel, lsc, false, 14, f64::INFINITY, pl.objects[0].end_time,
        );
        assert_eq!(tl.score_path.len(), 10, "100px linear slider splits into 10 segments of 10px");
    }

    #[test]
    fn stable_click_ignores_expired_object_past_hit50() {
        // Circle 0 at t=1000 (OD8 Hit50=120 -> expires at 1120).
        // Clicking at t=1130 (past Hit50) must be ignored in dispatch_clicks_stable and
        // emit the timeout miss via UpdatePostFor instead.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1130.0, position: (100.0, 100.0), left: true, right: false, smoke: false },
        ];
        let e = run_map_with_version(osu, 0, true, 20200101, &frames);
        let c0 = e.timeline.iter().find(|ev| ev.label == "circle").unwrap();
        assert_eq!(c0.result, HitResult::Miss);
        // Should not have logged a shake or early press-hit.
        assert!(e.shakes.is_empty());
    }

    #[test]
    fn lazer_loop_drops_backwards_time_frames_monotonically() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:9
ApproachRate:9.5
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
";
        let frames = vec![
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 999.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1020.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
        ];
        let e = run_map(osu, 0, false, &frames);
        assert_eq!(e.score.get_count(HitResult::Great), 1);
        assert!(e.snapshots.windows(2).all(|w| w[1].time > w[0].time));
        assert!(e.timeline.windows(2).all(|w| w[1].time >= w[0].time));
    }

    #[test]
    fn stable_score_v2_slider_head_accuracy_and_scoring() {
        use crate::mods::legacy_bits;

        // 1. SS on circle + slider (no inner tick -> exact 1_000_000 without repeat/tick order overshoot) + spinner.
        let osu_ss = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
200,200,2000,2,0,L|270:200,1,70
256,192,3500,12,0,4000,0:0:0:0:
";
        let mut frames_ss = vec![
            ReplayFrame { time: 500.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1000.0, position: (100.0, 100.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1050.0, position: (100.0, 100.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 2000.0, position: (200.0, 200.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 2250.0, position: (270.0, 200.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 2300.0, position: (270.0, 200.0), left: false, right: false, smoke: false },
        ];
        // Feed 60Hz frames across the spinner so SpunOut rotates through `3500..4016`.
        let mut st = 3500.0;
        while st <= 4016.0 {
            frames_ss.push(ReplayFrame { time: st, position: (256.0, 192.0), left: false, right: false, smoke: false });
            st += 16.0;
        }
        // SpunOut multiplies by 0.9 and adds `SmallBonus` (+100 per bonus spin).
        let e_nm_so = run_map(osu_ss, legacy_bits::SCOREV2 | legacy_bits::SPUN_OUT, true, &frames_ss);
        assert_eq!(e_nm_so.score.get_count(HitResult::Great), 3);
        let bonus_nm = (e_nm_so.score.get_count(HitResult::SmallBonus) as i64) * 100;
        assert_eq!(e_nm_so.score.classic_display_score(), crate::score::round_to_even((1_000_000 + bonus_nm) as f64 * 0.9) as i64);

        let e_dt_nf_so = run_map(
            osu_ss,
            legacy_bits::SCOREV2 | legacy_bits::DOUBLETIME | legacy_bits::NOFAIL | legacy_bits::SPUN_OUT,
            true,
            &frames_ss,
        );
        assert_eq!(e_dt_nf_so.score.get_count(HitResult::Great), 3);
        let bonus_dt = (e_dt_nf_so.score.get_count(HitResult::SmallBonus) as i64) * 100;
        assert_eq!(
            e_dt_nf_so.score.classic_display_score(),
            crate::score::round_to_even((1_000_000 + bonus_dt) as f64 * 1.2 * 0.9) as i64
        );

        // No-spinner map checks exact 1_000_000 (NM) and 1_200_000 (DT|NF|SV2) without SO.
        let osu_nospin = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
200,200,2000,2,0,L|270:200,1,70
";
        let frames_nospin = &frames_ss[..6];
        assert_eq!(run_map(osu_nospin, legacy_bits::SCOREV2, true, frames_nospin).score.classic_display_score(), 1_000_000);
        assert_eq!(
            run_map(
                osu_nospin,
                legacy_bits::SCOREV2 | legacy_bits::DOUBLETIME | legacy_bits::NOFAIL,
                true,
                frames_nospin,
            )
            .score
            .classic_display_score(),
            1_200_000
        );

        // 2. Slider head accuracy capping (OD8 -> hit300=31, hit100=75, hit50=119).
        let osu_slider = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
200,200,1000,2,0,L|340:200,1,140
";
        // Head hit at +50ms (Ok window), full ticks & tail hit -> Great in V1, Ok in V2.
        let frames_head_ok = vec![
            ReplayFrame { time: 500.0, position: (200.0, 200.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1050.0, position: (200.0, 200.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1250.0, position: (270.0, 200.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1500.0, position: (340.0, 200.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1550.0, position: (340.0, 200.0), left: false, right: false, smoke: false },
        ];
        assert_eq!(run_map(osu_slider, 0, true, &frames_head_ok).score.get_count(HitResult::Great), 1);
        assert_eq!(run_map(osu_slider, legacy_bits::SCOREV2, true, &frames_head_ok).score.get_count(HitResult::Ok), 1);

        // Head hit at +100ms (Meh window), full ticks & tail hit -> Meh in V2.
        let frames_head_meh = vec![
            ReplayFrame { time: 500.0, position: (200.0, 200.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1100.0, position: (200.0, 200.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1250.0, position: (270.0, 200.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1500.0, position: (340.0, 200.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1550.0, position: (340.0, 200.0), left: false, right: false, smoke: false },
        ];
        assert_eq!(run_map(osu_slider, legacy_bits::SCOREV2, true, &frames_head_meh).score.get_count(HitResult::Meh), 1);

        // Short slider (no inner tick, nested_len=2): head missed, tail hit (1/2 = 0.5) -> Ok in V1, Meh in V2.
        let osu_short = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
200,200,1000,2,0,L|270:200,1,70
";
        let frames_head_miss = vec![
            ReplayFrame { time: 500.0, position: (270.0, 200.0), left: false, right: false, smoke: false },
            ReplayFrame { time: 1150.0, position: (270.0, 200.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1250.0, position: (270.0, 200.0), left: true, right: false, smoke: false },
            ReplayFrame { time: 1300.0, position: (270.0, 200.0), left: false, right: false, smoke: false },
        ];
        assert_eq!(run_map(osu_short, 0, true, &frames_head_miss).score.get_count(HitResult::Ok), 1);
        assert_eq!(run_map(osu_short, legacy_bits::SCOREV2, true, &frames_head_miss).score.get_count(HitResult::Meh), 1);

        // 3. Lazer (!classic) replay stays isolated from stable ScoreV2.
        let e_lazer = run_map(osu_nospin, legacy_bits::SCOREV2, false, frames_nospin);
        assert_eq!(e_lazer.score.score_v2_stable(), 0);
    }

    #[test]
    fn stable_modern_slider_ticks_use_while_10ms_guard_and_skip_tick_reset() {
        // Single-segment Linear slider (length=400, velocity=140/500=0.28 px/ms, tick_distance=140).
        // Span 0: ticks at 140 (1500ms) and 280 (2000ms); 420 > 400.
        // With expected_distance=281 (length=281, 10ms guard=2.8px):
        // tick at 140 leaves 141px (>2.8 -> kept), tick at 280 leaves 1px (<=2.8 -> suppressed, skip_tick=true -> resets carry to 0.0 for reverse span).
        let make_osu = |len: u32, spans: u32| {
            format!(
                "osu file format v14\n\
                 [General]\nMode: 0\n\
                 [Difficulty]\nHPDrainRate:5\nCircleSize:4\nOverallDifficulty:8\nApproachRate:9\nSliderMultiplier:1.4\nSliderTickRate:1\n\
                 [TimingPoints]\n0,500,4,1,0,100,1,0\n\
                 [HitObjects]\n100,100,1000,2,0,L|500:100,{spans},{len}\n"
            )
        };

        // 1) Long single-segment linear slider generates multiple ticks (while, not if).
        let m_long = beatmap::decode(&make_osu(400, 1)).unwrap();
        let p_long = crate::process::process(&m_long, m_long.difficulty, true, false);
        let (path, vel, td, sc) = match &p_long.objects[0].kind {
            ProcKind::Slider { path, velocity, tick_distance, span_count, .. } => {
                (path, *velocity, *tick_distance, *span_count)
            }
            _ => unreachable!(),
        };
        let t_long = crate::stable_slider::compute_stable_slider_timing(
            1000.0, p_long.objects[0].position, path, vel, td, sc, false, p_long.objects[0].end_time,
        );
        // `100.0 * 1.4 / 500.0` is slightly above exact 0.28 in f64, so `floor(140 / vel) = 499`.
        assert_eq!(
            t_long.tick_times,
            vec![
                1000.0 + ((td as f32 as f64) / vel).floor(),
                1000.0 + (((2.0 * td) as f32 as f64) / vel).floor(),
            ]
        );
        assert_eq!(t_long.tick_times, vec![1499.0, 1999.0]);

        // 2) Tick within <= 10ms of span end triggers skip_tick and resets carry to 0.0 for span 1.
        let m_guard = beatmap::decode(&make_osu(281, 2)).unwrap();
        let p_guard = crate::process::process(&m_guard, m_guard.difficulty, true, false);
        let (path2, vel2, td2, sc2) = match &p_guard.objects[0].kind {
            ProcKind::Slider { path, velocity, tick_distance, span_count, .. } => {
                (path, *velocity, *tick_distance, *span_count)
            }
            _ => unreachable!(),
        };
        let t_guard = crate::stable_slider::compute_stable_slider_timing(
            1000.0, p_guard.objects[0].position, path2, vel2, td2, sc2, false, p_guard.objects[0].end_time,
        );
        // Span 0: 140 -> 1500ms (280 suppressed by 10ms guard).
        // Span 1 (carry reset to 0): 281 + 140 = 421 -> 2503ms (561 suppressed by 10ms guard).
        assert_eq!(t_guard.tick_times.len(), 2, "ticks={:?}", t_guard.tick_times);
        assert_eq!(t_guard.tick_times[0], 1499.0);
        assert_eq!(t_guard.tick_times[1], 1000.0 + ((421.0f32 as f64) / vel2).floor());

        // 3) expected_distance == None and tick_distance == INFINITY (NaN timing point -> 0 ticks).
        let path_no_exp = crate::path::SliderPath::new(path.control_points.clone(), None);
        let t_nan_modern = crate::stable_slider::compute_stable_slider_timing(
            1000.0, p_long.objects[0].position, &path_no_exp, vel, f64::INFINITY, 1, false, p_long.objects[0].end_time,
        );
        assert!(t_nan_modern.tick_times.is_empty());
        let t_no_exp_modern = crate::stable_slider::compute_stable_slider_timing(
            1000.0, p_long.objects[0].position, &path_no_exp, vel, 140.0, 1, false, p_long.objects[0].end_time,
        );
        assert_eq!(t_no_exp_modern.tick_times, vec![1499.0, 1999.0]);
        let t_nan_2015 = crate::stable_slider::compute_stable_slider_timing_2015(
            1000.0, p_long.objects[0].position, &path_no_exp, vel, 1, false, 14, f64::INFINITY, p_long.objects[0].end_time,
        );
        assert!(t_nan_2015.tick_times.is_empty());
        let t_no_exp_2015 = crate::stable_slider::compute_stable_slider_timing_2015(
            1000.0, p_long.objects[0].position, &path_no_exp, vel, 1, false, 14, 140.0, p_long.objects[0].end_time,
        );
        assert!(!t_no_exp_2015.tick_times.is_empty());
    }

    #[test]
    fn stable_2018_650ms_break_consistent_and_malformed_break_ignored() {
        // Exact 650ms break [2000, 2650] between objects at 1000 and 4000, plus a malformed break
        // [5000, 7000] containing an intermediate object at 6000.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Events]
2,2000,2650
2,5000,7000
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:5
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
200,100,4000,1,0,0:0:0:0:
300,100,6000,1,0,0:0:0:0:
400,100,8000,1,0,0:0:0:0:
";
        let e_2018 = run_map_with_version(osu, 0, true, 20180101, &[]);
        assert!(!e_2018.old_stable_2015 && e_2018.old_spinner_scoring);
        assert_eq!(e_2018.health.no_drain, vec![(1000.0, 4000.0)]);

        let e_2015 = run_map_with_version(osu, 0, true, 20150101, &[]);
        assert!(e_2015.old_stable_2015);
        assert!(e_2015.health.no_drain.is_empty());

        // Also ensure drain_rate for 2018 (exact 650ms break valid) > 2015 (ignored).
        assert!(e_2018.health.drain_rate > e_2015.health.drain_rate);
    }

    #[test]
    fn stable_modern_same_frame_double_tap_on_slider_head_does_not_penetrate() {
        // Overlapping slider (head at 1000) and circle (at 1000) at the same position.
        // Same-frame left+right click in modern stable must hit the slider head and absorb
        // the second click (slider.IsHit stays false while slider.HeadIsHit becomes true).
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
200,200,1000,2,0,L|300:200,1,100
200,200,1000,1,0,0:0:0:0:
";
        let mut e = make_engine_with_version(osu, 0, true, 20231219);
        e.tick_stable_frame(500.0, Vec2::new(200.0, 200.0), false, false);
        e.tick_stable_frame(1000.0, Vec2::new(200.0, 200.0), true, true);
        let head_idx = head_index_of(&e.objects[0]).unwrap();
        assert!(e.runtime[0].nested_judged[head_idx], "slider head should be hit");
        assert!(!e.runtime[1].judged, "second key must be absorbed by slider, not hit circle underneath");
    }

    #[test]
    fn stable_modern_stack_ignore_uses_immediate_input_order_predecessor_and_visibility() {
        // Three stacked circles at (200,200) spaced close enough that they stack.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
200,200,1000,1,0,0:0:0:0:
200,200,1010,1,0,0:0:0:0:
200,200,1020,1,0,0:0:0:0:
";
        let mut e = make_engine_with_version(osu, 0, true, 20231219);
        // Ensure all three have stack_height > 0 for the test regardless of StackLeniency.
        e.objects[0].stack_height = 2;
        e.objects[1].stack_height = 1;
        e.objects[2].stack_height = 0;

        // Case B: immediate predecessor (obj 0) is stacked, visible, and unjudged -> Ignore.
        assert_eq!(e.can_be_hit_stable(1, true, 1005.0), ClickAction::Ignore);

        // Case A: immediate predecessor (obj 1) is already judged, while obj 0 is still unjudged.
        // Modern stable checks input_order[pos - 1] (obj 1), NOT alive_stable (obj 0),
        // so it must NOT return Ignore (returns Shake due to notelock against unjudged obj 0).
        e.runtime[1].judged = true;
        assert_eq!(e.can_be_hit_stable(2, true, 1005.0), ClickAction::Shake);

        // Visibility check: if obj 0 is past EndTime + 240, it is no longer visible -> no Ignore.
        e.runtime[1].judged = false;
        assert_ne!(e.can_be_hit_stable(1, true, 1241.0), ClickAction::Ignore);
    }

    #[test]
    fn stable_modern_notelock_truncates_fractional_ms_like_int() {
        // Circle A at 1000.0, Circle B at 1003.4.
        // Integer comparison: 1000 + 3 < 1003 is FALSE, so clicking B at 1003.0 must NOT notelock.
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
100,100,1000,1,0,0:0:0:0:
300,100,1003.4,1,0,0:0:0:0:
";
        let e = make_engine_with_version(osu, 0, true, 20231219);
        assert_eq!(e.can_be_hit_stable(1, true, 1003.0), ClickAction::Hit);
    }

    #[test]
    fn stable_modern_spinner_settles_strictly_after_end_time() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
256,192,1000,12,0,2000,0:0:0:0:
";
        let mut e = make_engine_with_version(osu, 0, true, 20231219);
        e.tick_stable_frame(1000.0, Vec2::new(256.0, 192.0), false, false);
        e.tick_stable_frame(2000.0, Vec2::new(256.0, 192.0), false, false);
        assert!(!e.runtime[0].judged, "modern stable spinner must not settle at t == end_time");
        e.tick_stable_frame(2001.0, Vec2::new(256.0, 192.0), false, false);
        assert!(e.runtime[0].judged, "modern stable spinner should settle at t > end_time");
    }

    #[test]
    fn stable_hr_f64_hit50_and_preempt_boundaries() {
        let make_osu = |od: f32, ar: f32| {
            format!(
                "osu file format v14\n\
                 [General]\nMode: 0\n\
                 [Difficulty]\nHPDrainRate:5\nCircleSize:4\nOverallDifficulty:{od}\nApproachRate:{ar}\n\
                 [TimingPoints]\n0,500,4,1,0,100,1,0\n\
                 [HitObjects]\n256,192,1000,1,0,0:0:0:0:\n"
            )
        };
        let hr = crate::mods::legacy_bits::HARDROCK;

        let mut e7 = make_engine_with_version(&make_osu(7.0, 7.0), hr, true, 20231219);
        e7.set_base_ar(7.0);
        assert_eq!(e7.stable_hit50, 102);
        assert_eq!(e7.stable_preempt, 480);

        let mut e35 = make_engine_with_version(&make_osu(3.5, 3.5), hr, true, 20231219);
        e35.set_base_ar(3.5);
        assert_eq!(e35.stable_hit50, 151);
        assert_eq!(e35.stable_preempt, 1212);
    }

    #[test]
    fn stable_result_for_truncates_time_before_abs_diff() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
256,192,1000,1,0,0:0:0:0:
";
        let e = make_engine_with_version(osu, 0, true, 20231219);
        // OD8 hit300=32ms: verify truncation of 999.7 -> 999 gives |999 - 1000| = 1 (same as 999.0),
        // and |968 - 1000| = 32 is Ok whereas |968.7 - 1000| = 31.3 would falsely be Great.
        assert_eq!(e.stable_hit300, 32);
        assert_eq!(e.stable_result_for(968.7 as i64, 1000), HitResult::Ok);
        assert_eq!(e.stable_result_for(999.7 as i64, 1000), e.stable_result_for(999, 1000));
    }

    #[test]
    fn stable_slider_head_timeout_miss_does_not_overwrite_down_button() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
200,200,1000,2,0,L|220:200,1,20
";
        let mut e = make_engine_with_version(osu, 0, true, 20231219);
        // Ultra-short slider ends before OD8 hit50 (120ms); body settles at t=1080 (keys released),
        // then head times out in Phase 3 at t=1121 while left is pressed.
        assert_eq!(e.stable_hit50, 120);
        e.tick_stable_frame(1000.0, Vec2::new(50.0, 50.0), false, false);
        e.tick_stable_frame(1080.0, Vec2::new(50.0, 50.0), false, false);
        assert!(e.runtime[0].judged, "body should be settled before head timeout");
        e.tick_stable_frame(1121.0, Vec2::new(50.0, 50.0), true, false);
        let head_idx = head_index_of(&e.objects[0]).unwrap();
        assert!(e.runtime[0].nested_judged[head_idx]);
        assert_eq!(e.runtime[0].nested_results[head_idx], Some(HitResult::LargeTickMiss));
        assert_eq!(e.runtime[0].slider.stable_down_button, 0);
    }

    #[test]
    fn stable_slider_multi_point_frame_crossing_uses_last_passed_score_type() {
        let osu = "\
osu file format v14
[General]
Mode: 0
[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1
[TimingPoints]
0,500,4,1,0,100,1,0
[HitObjects]
200,200,1000,2,0,L|400:200,2,200
";
        let mut e = make_engine_with_version(osu, 0, true, 20231219);
        e.score.configure_score_v1(1.0, 1.0);
        // Hit slider head at t=1000 (score_v1 += 30, combo = 1).
        e.tick_stable_frame(1000.0, Vec2::new(200.0, 200.0), true, false);
        let score_after_head = e.score.classic_display_score();
        assert_eq!(score_after_head, 30);
        // Jump in one frame past both span-0 inner tick (~1499) and repeat (~1714) while holding on ball.
        let repeat_t = e.runtime[0].slider.stable_repeat_times[0];
        e.tick_stable_frame(repeat_t, Vec2::new(400.0, 200.0), true, false);
        // First unsettled point is the inner tick, but because the repeat was also passed in
        // the same frame (and slider body has not ended yet), the hit awards +30 instead of +10.
        assert_eq!(e.score.classic_display_score() - score_after_head, 30);
    }
}
