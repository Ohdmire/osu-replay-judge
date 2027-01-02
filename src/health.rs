//! Port of the osu! health processors:
//!
//! - `osu.Game/Rulesets/Scoring/HealthProcessor.cs` - the 0..1 health
//!   bindable, the fail condition (bonus results exempt)
//! - `osu.Game/Rulesets/Scoring/DrainingHealthProcessor.cs` - constant
//!   drain between `DrainStartTime` (first object start) and the last
//!   object end, no-drain periods around beatmap breaks, the perfect-play
//!   drain-rate solver (`ComputeDrainRate`) targeting the HP-curve of
//!   minimum health (0.99 / 0.9 / 0.4 at HP 0 / 5 / 10)
//! - `osu.Game.Rulesets.Osu/Scoring/OsuHealthProcessor.cs` - the per-result
//!   health increase table (miss amounts scale with the beatmap HP drain)
//!   and the combo-end bonus (`ComboResult` Perfect/Good/None tracking)
//!
//! The live playthrough is reconstructed from the judgement timeline
//! (`Engine::timeline`, already in lazer's applied order with lazer's
//! `TimeAbsolute` stamps): drain integrates linearly between judgements
//! and each increase clamps the same way the framework `BindableDouble`
//! (min 0 max 1) does, so a post-hoc walk reproduces the interleaved
//! frame-drain + apply exactly.

use crate::score::HitResult;

/// Resolved health state of a playthrough (Engine::health).
#[derive(Clone, Debug, Default)]
pub struct HealthInfo {
    /// Solved drain rate (health units per ms) - `DrainRate`.
    pub drain_rate: f64,
    /// First object start time - the `DrainStartTime` the player passes
    /// (`playableBeatmap.HitObjects[0].StartTime`).
    pub drain_start: f64,
    /// Last object end time - `gameplayEndTime`.
    pub drain_end: f64,
    /// No-drain periods around breaks (`PeriodTracker` over
    /// `beatmap.Breaks`): each break widens to
    /// `[last object end <= break.start, first object start >= break.end]`.
    pub no_drain: Vec<(f64, f64)>,
    /// Spinner active spans `(start, end)` where osu!stable (post-20190510)
    /// applies `0.25x` passive drain. Empty for lazer replays and pre-20190510
    /// old-spinner replays.
    pub spinner_ranges: Vec<(f64, f64)>,
    /// `(time, health after increase)` per timeline judgement, in
    /// timeline order. Health at an arbitrary time interpolates the
    /// drain backwards from the next-latest entry (`health_at`).
    pub events: Vec<(f64, f64)>,
    /// The default fail condition fired at some point (`Health.Value
    /// <= 0` on a non-bonus judgement). Informational - replays of
    /// passing scores never set this.
    pub failed: bool,
}

/// One top-level object for the osu!stable (`danser-go` `HealthProcessor`)
/// drain solver.
pub struct StableHealthObject {
    pub start: f64,
    pub end: f64,
    /// Head + repeats + tail count (`span_count + 1`) for sliders; 0 otherwise.
    pub slider_repeats: usize,
    /// Inner slider tick count (`NestedKind::Tick`) for sliders; 0 otherwise.
    pub slider_ticks: usize,
    /// Required half-spins (`floor((end - start) / 1000 * SpinnerRatio)`) for spinners; 0 otherwise.
    pub spinner_spins: usize,
    /// True when this object ends its combo (last object, or next object starts a new combo).
    pub is_combo_end: bool,
}

/// osu!stable (`danser-go` `HealthProcessor.addResultInternal`) health delta
/// normalized to `[0.0, 1.0]` (`MaxHp = 200.0`).
///
/// Key differences from Lazer's `OsuLegacyHealthProcessor`:
/// - Low HP (`HP < 5`) scales `Ok` (100) and `Meh` (50) recovery up to `8x`
///   via `DifficultyRange(hp, 8 * base, base, base)`.
/// - Intermediate spinner half-spins (`"sspin"` / `is_spinner_spin`) grant
///   `HpSpinnerSpin` (`1.7 / 200.0 = 0.0085`).
/// - Misses are never multiplied by `hp_mult_normal`.
pub fn increase_for_stable(
    result: HitResult,
    is_slider_tick: bool,
    is_spinner_spin: bool,
    hp_drain: f64,
    hp_mult_normal: f64,
) -> f64 {
    if is_spinner_spin {
        return hp_mult_normal * 0.0085;
    }
    match result {
        HitResult::SmallTickMiss | HitResult::LargeTickMiss => {
            difficulty_range(hp_drain, -0.02, -0.075, -0.14)
        }
        HitResult::Miss => difficulty_range(hp_drain, -0.03, -0.125, -0.2),
        HitResult::SmallTickHit => hp_mult_normal * 0.02,
        HitResult::SliderTailHit | HitResult::LargeTickHit => {
            if is_slider_tick {
                hp_mult_normal * 0.015
            } else {
                hp_mult_normal * 0.02
            }
        }
        HitResult::Meh => hp_mult_normal * difficulty_range(hp_drain, 8.0 * 0.002, 0.002, 0.002),
        HitResult::Ok => hp_mult_normal * difficulty_range(hp_drain, 8.0 * 0.011, 0.011, 0.011),
        HitResult::Great => hp_mult_normal * 0.03,
        HitResult::SmallBonus => hp_mult_normal * 0.0085,
        HitResult::LargeBonus => hp_mult_normal * 0.01,
        _ => 0.0,
    }
}

/// osu!stable `HealthProcessor.CalculateRate` (ported from `danser-go`
/// `app/rulesets/osu/healthprocessor.go`), normalized to `MaxHp = 200.0`.
///
/// Uses `beatmap_version = 14` (v8+ break semantics). Use
/// [`compute_drain_rate_stable_for_version`] to match pre-v8 beatmaps where
/// `[prev_obj.end, break.start]` continues draining.
///
/// Returns `(passive_drain_per_ms, hp_mult_normal, hp_mult_combo_end)`.
pub fn compute_drain_rate_stable(
    objects: &[StableHealthObject],
    drain_start: f64,
    breaks: &[(f64, f64)],
    hp_drain: f64,
) -> (f64, f64, f64) {
    compute_drain_rate_stable_for_version(objects, drain_start, breaks, hp_drain, 14)
}

/// Version-aware variant of [`compute_drain_rate_stable`].
pub fn compute_drain_rate_stable_for_version(
    objects: &[StableHealthObject],
    drain_start: f64,
    breaks: &[(f64, f64)],
    hp_drain: f64,
    beatmap_version: i32,
) -> (f64, f64, f64) {
    compute_drain_rate_stable_with_options(
        objects,
        drain_start,
        breaks,
        hp_drain,
        beatmap_version,
        true,
    )
}

/// Version- and client-era-aware variant of [`compute_drain_rate_stable`].
/// When `check_overkill` is `false` (pre-20190510),
/// the post-object slider/spinner overkill guard is skipped.
/// When `check_overkill` is `false`, this wrapper also ignores breaks with
/// duration `<= 650ms`. Use [`compute_drain_rate_stable_for_era`] when the
/// `650ms` break cutoff (`<= 2015`) and overkill guard (`< 20190510`) differ
/// (e.g., `2016–2019.05.09` replays).
pub fn compute_drain_rate_stable_with_options(
    objects: &[StableHealthObject],
    drain_start: f64,
    breaks: &[(f64, f64)],
    hp_drain: f64,
    beatmap_version: i32,
    check_overkill: bool,
) -> (f64, f64, f64) {
    compute_drain_rate_stable_for_era(
        objects,
        drain_start,
        breaks,
        hp_drain,
        beatmap_version,
        !check_overkill,
        check_overkill,
    )
}

/// Full era-aware variant of [`compute_drain_rate_stable`] separating the
/// `650ms` break duration filter (`ignore_eq_650`: `b1 - b0 > 650.0` for 2015
/// vs `>= 650.0` for 2016+) from the post-object overkill guard
/// (`check_overkill`: enabled for `20190510+`).
///
/// Breaks are sorted by start time and checked with a single `if` per object.
pub fn compute_drain_rate_stable_for_era(
    objects: &[StableHealthObject],
    drain_start: f64,
    breaks: &[(f64, f64)],
    hp_drain: f64,
    beatmap_version: i32,
    ignore_eq_650: bool,
    check_overkill: bool,
) -> (f64, f64, f64) {
    if objects.is_empty() {
        return (0.00025, 1.0, 1.0);
    }

    let lowest_hp_ever = difficulty_range(hp_drain, 0.975, 0.8, 0.3);
    let lowest_hp_combo_end = difficulty_range(hp_drain, 0.99, 0.85, 0.4);
    let lowest_hp_end = difficulty_range(hp_drain, 0.99, 0.9, 0.4);
    let hp_recovery_available = difficulty_range(hp_drain, 0.04, 0.02, 0.0);

    let mut breaks: Vec<(f64, f64)> = breaks
        .iter()
        .copied()
        .filter(|&(b0, b1)| {
            if ignore_eq_650 {
                b1 - b0 > 650.0
            } else {
                b1 - b0 >= 650.0
            }
        })
        .collect();
    breaks.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));

    let mut passive_drain = 0.00025f64; // 0.05 / 200.0
    let mut mult_normal = 1.0f64;
    let mut mult_combo_end = 1.0f64;

    loop {
        let mut current_hp = 1.0f64;
        let mut current_hp_uncapped = 1.0f64;
        let mut last_time = drain_start;
        let mut current_break = 0usize;
        let mut combo_too_low_count = 0usize;
        let mut fail = false;

        let add_hp = |amount: f64, cur: &mut f64, uncapped: &mut f64| {
            *uncapped = (*uncapped + amount).max(0.0);
            *cur = (*cur + amount).clamp(0.0, 1.0);
        };

        for obj in objects {
            let mut break_time = 0.0f64;
            if current_break < breaks.len() {
                let (b0, b1) = breaks[current_break];
                if b0 >= last_time && b1 <= obj.start {
                    if beatmap_version < 8 {
                        // Match `danser-go` v < 8 (`healthprocessor.go`):
                        // subtract only the break length so both `[last_time, b0]`
                        // and `[b1, obj.start]` drain.
                        break_time = b1 - b0;
                    } else {
                        // Match v8+ drain calculation: skip up to `b1` so
                        // `[pause.End, obj.start]` continues draining.
                        last_time = b1;
                    }
                    current_break += 1;
                }
            }

            let pre = passive_drain * (obj.start - (last_time + break_time)).max(0.0);
            add_hp(-pre, &mut current_hp, &mut current_hp_uncapped);
            last_time = obj.end;

            if current_hp <= lowest_hp_ever {
                fail = true;
                passive_drain *= 0.96;
                break;
            }

            let decr = passive_drain * (obj.end - obj.start).max(0.0);
            let hp_overkill = (decr - current_hp).max(0.0);
            add_hp(-decr, &mut current_hp, &mut current_hp_uncapped);

            for _ in 0..obj.slider_repeats {
                add_hp(mult_normal * 0.02, &mut current_hp, &mut current_hp_uncapped);
            }
            for _ in 0..obj.slider_ticks {
                add_hp(mult_normal * 0.015, &mut current_hp, &mut current_hp_uncapped);
            }
            for _ in 0..obj.spinner_spins {
                add_hp(mult_normal * 0.0085, &mut current_hp, &mut current_hp_uncapped);
            }

            if check_overkill && hp_overkill > 0.0 && current_hp - hp_overkill <= lowest_hp_ever {
                fail = true;
                passive_drain *= 0.96;
                break;
            }

            if obj.is_combo_end {
                // Hit300g = Hit300 (6/200) + GekiAddition (14/200)
                add_hp(
                    mult_normal * 0.03 + mult_combo_end * 0.07,
                    &mut current_hp,
                    &mut current_hp_uncapped,
                );
                if current_hp < lowest_hp_combo_end {
                    combo_too_low_count += 1;
                    if combo_too_low_count > 2 {
                        mult_combo_end *= 1.07;
                        mult_normal *= 1.03;
                        fail = true;
                        break;
                    }
                }
            } else {
                add_hp(mult_normal * 0.03, &mut current_hp, &mut current_hp_uncapped);
            }
        }

        if !fail && current_hp < lowest_hp_end {
            fail = true;
            passive_drain *= 0.94;
            mult_combo_end *= 1.01;
            mult_normal *= 1.01;
        }

        let recovery = (current_hp_uncapped - 1.0) / objects.len() as f64;
        if !fail && recovery < hp_recovery_available {
            fail = true;
            passive_drain *= 0.96;
            mult_combo_end *= 1.02;
            mult_normal *= 1.01;
        }

        if mult_normal.is_infinite() || mult_combo_end.is_infinite() {
            return (0.0, 1.0, 1.0);
        }

        if !fail {
            return (passive_drain, mult_normal, mult_combo_end);
        }
    }
}

/// `IBeatmapDifficultyInfo.DifficultyRange` (linear interpolation through
/// `mid` at 5, `min` at 0 and `max` at 10).
pub fn difficulty_range(hp: f64, min: f64, mid: f64, max: f64) -> f64 {
    if hp > 5.0 {
        mid + (max - mid) * (hp - 5.0) / 5.0
    } else if hp < 5.0 {
        mid + (mid - min) * (hp - 5.0) / 5.0
    } else {
        mid
    }
}

/// The minimum-health solver target at the beatmap's HP drain rate
/// (`DrainingHealthProcessor`: 0.99 / 0.9 / 0.4 at HP 0 / 5 / 10).
pub fn target_minimum_health(hp_drain: f64) -> f64 {
    difficulty_range(hp_drain, 0.99, 0.9, 0.4)
}

/// `OsuHealthProcessor.getHealthIncreaseFor`: the health delta of one
/// judgement. `is_slider_tick` distinguishes `SliderTick` nested objects
/// (+0.015) from the slider's head/repeat/tail (+0.02) for the large-tick
/// hit results; misses scale with the beatmap HP drain rate.
pub fn increase_for(result: HitResult, is_slider_tick: bool, hp_drain: f64) -> f64 {
    match result {
        HitResult::SmallTickMiss | HitResult::LargeTickMiss => {
            difficulty_range(hp_drain, -0.02, -0.075, -0.14)
        }
        HitResult::Miss => difficulty_range(hp_drain, -0.03, -0.125, -0.2),
        // Classic slider mechanics: this result comes from the tail.
        HitResult::SmallTickHit => 0.02,
        HitResult::SliderTailHit | HitResult::LargeTickHit => {
            if is_slider_tick {
                0.015
            } else {
                0.02
            }
        }
        HitResult::Meh => 0.002,
        HitResult::Ok => 0.011,
        HitResult::Great => 0.03,
        HitResult::SmallBonus => 0.0085,
        HitResult::LargeBonus => 0.01,
        _ => 0.0,
    }
}

/// `HitResult.IsBonus` (SmallBonus / LargeBonus).
pub fn is_bonus(result: HitResult) -> bool {
    matches!(result, HitResult::SmallBonus | HitResult::LargeBonus)
}

/// `DrainingHealthProcessor.ComputeDrainRate`: binary-search-ish solver
/// walking the PERFECT-play increase list (`IsSimulating` collection,
/// max results, bonus results excluded) until the lowest health reached
/// sits within 0.01 of the target. Break periods skip their whole
/// inter-object gap (`while Breaks[currentBreak].EndTime <= currentTime:
/// lastTime = currentTime`).
pub fn compute_drain_rate(
    increases: &[(f64, f64)],
    drain_start: f64,
    breaks: &[(f64, f64)],
    target_minimum: f64,
) -> f64 {
    if increases.len() <= 1 {
        return 0.0;
    }

    const MINIMUM_HEALTH_ERROR: f64 = 0.01;

    // `Beatmap.Breaks` iterated by EndTime; sort defensively (the decoder
    // keeps file order).
    let mut breaks: Vec<(f64, f64)> = breaks.to_vec();
    breaks.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());

    let mut adjustment: i32 = 1;
    let mut result = 1.0f64;

    while adjustment > 0 {
        let mut current_health = 1.0f64;
        let mut lowest_health = 1.0f64;
        let mut current_break = 0usize;

        for (i, (time, amount)) in increases.iter().enumerate() {
            let last_time = if i > 0 { increases[i - 1].0 } else { drain_start };
            let mut last_time = last_time;

            while current_break < breaks.len() && breaks[current_break].1 <= *time {
                // Two hit objects separated by a break: no drain for the
                // full duration between them.
                last_time = *time;
                current_break += 1;
            }

            current_health -= (time - last_time) * result;
            lowest_health = lowest_health.min(current_health);
            current_health = (current_health + amount).min(1.0);

            // Common scenario for when the drain rate is definitely too harsh.
            if lowest_health < 0.0 {
                break;
            }
        }

        // Stop within a reasonable offset of the target.
        if (lowest_health - target_minimum).abs() <= MINIMUM_HEALTH_ERROR {
            break;
        }

        adjustment = adjustment.wrapping_mul(2);
        result += 1.0 / adjustment as f64 * (lowest_health - target_minimum).signum();
    }

    result
}

/// One top-level object for the legacy solver: its drain-relevant span,
/// the health increases of its nested judgements (max results, at the
/// object's own multipliers), and the top-level object's own increase.
pub struct LegacyObject {
    pub start: f64,
    pub end: f64,
    /// Nested increases, in nested order (spinner bonus ticks excluded -
    /// `OsuLegacyHealthProcessor.EnumerateNestedHitObjects`).
    pub nested: Vec<f64>,
    /// The top-level object's own max-result increase (the classic slider
    /// body is judged Great at the end; a non-classic body would be
    /// IgnoreHit = 0).
    pub own: f64,
}

/// `LegacyDrainingHealthProcessor.ComputeDrainRate` - the stable-style
/// iterative solver used by `ModClassic` ("Classic health" default on):
/// a per-object walk draining `testDrop` before each object's start and
/// across its duration, with four fail conditions easing the drop and
/// adapting `HpMultiplierNormal`. Returns `(drain_rate, hp_multiplier)` -
/// the multiplier applies to LIVE increases too (the real playthrough's
/// `Reset(false)` never recomputes it).
pub fn compute_drain_rate_legacy(
    objects: &[LegacyObject],
    drain_start: f64,
    breaks: &[(f64, f64)],
    hp_drain: f64,
) -> (f64, f64) {
    let lowest_hp_ever = difficulty_range(hp_drain, 0.975, 0.8, 0.3);
    let lowest_hp_end = difficulty_range(hp_drain, 0.99, 0.9, 0.4);
    let hp_recovery_available = difficulty_range(hp_drain, 0.04, 0.02, 0.0);

    let mut breaks: Vec<(f64, f64)> = breaks.to_vec();
    breaks.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());

    let mut test_drop = 0.00025f64;
    let mut multiplier = 1.0f64;

    loop {
        let (mut current_hp, mut current_hp_uncapped) = (1.0f64, 1.0f64);
        let mut lowest_hp = 1.0f64;
        let mut last_time = drain_start;
        let mut current_break = 0usize;
        let mut fail = false;

        for obj in objects {
            while current_break < breaks.len() && breaks[current_break].1 <= obj.start {
                // Objects separated by a break: no drain between them.
                last_time = obj.start;
                current_break += 1;
            }

            let pre = test_drop * (obj.start - last_time);
            current_hp_uncapped = (current_hp_uncapped - pre).max(0.0);
            current_hp = (current_hp - pre).max(0.0);
            last_time = obj.end;

            lowest_hp = lowest_hp.min(current_hp);
            if current_hp <= lowest_hp_ever {
                fail = true;
                test_drop *= 0.96;
                break;
            }

            let hp_reduction = test_drop * (obj.end - obj.start);
            let hp_overkill = (hp_reduction - current_hp).max(0.0);
            current_hp_uncapped = (current_hp_uncapped - hp_reduction).max(0.0);
            current_hp = (current_hp - hp_reduction).max(0.0);

            for &amount in &obj.nested {
                current_hp_uncapped += multiplier * amount;
                current_hp = (current_hp + multiplier * amount).clamp(0.0, 1.0);
            }

            // Long sliders / spinners overkill at lower drain levels than
            // they should (HP capped during the increases above).
            if hp_overkill > 0.0 && current_hp - hp_overkill <= lowest_hp_ever {
                fail = true;
                test_drop *= 0.96;
                break;
            }

            current_hp_uncapped += multiplier * obj.own;
            current_hp = (current_hp + multiplier * obj.own).clamp(0.0, 1.0);
        }

        if objects.is_empty() {
            return (test_drop, multiplier);
        }

        if !fail && current_hp < lowest_hp_end {
            fail = true;
            test_drop *= 0.94;
            multiplier *= 1.01;
        }

        let recovery = (current_hp_uncapped - 1.0) / (objects.len() as f64).max(1.0);
        if !fail && recovery < hp_recovery_available {
            fail = true;
            test_drop *= 0.96;
            multiplier *= 1.01;
        }

        if !fail && multiplier.is_infinite() {
            // Diverged to infinity: pass with zero drain.
            multiplier = 1.0;
            return (0.0, multiplier);
        }

        if !fail {
            return (test_drop, multiplier);
        }
    }
}

/// Drainable time across `[a, b]`: the drain window minus every no-drain
/// period (lazer drains per Update frame with the frame clamped into the
/// drain window, and skips frames inside a no-drain period entirely).
pub fn drain_span(info: &HealthInfo, a: f64, b: f64) -> f64 {
    if info.drain_rate <= 0.0
        || !info.drain_start.is_finite()
        || !info.drain_end.is_finite()
        || !a.is_finite()
        || !b.is_finite()
        || b <= a
    {
        return 0.0;
    }
    let a = a.max(info.drain_start).min(info.drain_end);
    let b = b.max(info.drain_start).min(info.drain_end);
    if b <= a {
        return 0.0;
    }
    let mut span = b - a;
    for &(p0, p1) in &info.no_drain {
        if !p0.is_finite() || !p1.is_finite() || p1 <= p0 {
            continue;
        }
        let o0 = p0.max(a);
        let o1 = p1.min(b);
        if o1 > o0 {
            span -= o1 - o0;
        }
    }
    // On osu!stable (post-20190510), passive drain during active spinners is 0.25x.
    if !info.spinner_ranges.is_empty() {
        let mut spinner_overlap = 0.0;
        for &(s0, s1) in &info.spinner_ranges {
            if !s0.is_finite() || !s1.is_finite() || s1 <= s0 {
                continue;
            }
            let o0 = s0.max(a);
            let o1 = s1.min(b);
            if o1 <= o0 {
                continue;
            }
            let mut active = o1 - o0;
            for &(p0, p1) in &info.no_drain {
                if !p0.is_finite() || !p1.is_finite() || p1 <= p0 {
                    continue;
                }
                let n0 = p0.max(o0);
                let n1 = p1.min(o1);
                if n1 > n0 {
                    active -= n1 - n0;
                }
            }
            spinner_overlap += active.max(0.0);
        }
        span -= 0.75 * spinner_overlap;
    }
    span.max(0.0)
}

/// Health at time `t`: the latest event's clamped health minus the drain
/// up to `t` (the same reconstruction `HealthProcessor.Update` produces
/// between judgements).
pub fn health_at(info: &HealthInfo, t: f64) -> f64 {
    let n = info.events.partition_point(|e| e.0 <= t);
    let (hp, last_t) = if n == 0 {
        (1.0, info.drain_start)
    } else {
        let e = info.events[n - 1];
        (e.1, e.0)
    };
    (hp - info.drain_rate * drain_span(info, last_t, t)).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_drain_rate_terminates_on_non_converging_map() {
        // Two hit objects at the exact same timestamp: lowest_health stays 1.0
        // regardless of drain rate while target_minimum is 0.9 at HP=5.
        // Matches `DrainingHealthProcessor.ComputeDrainRate` 32-bit int overflow termination.
        let increases = vec![(1000.0, 0.03), (1000.0, 0.03)];
        let rate = compute_drain_rate(&increases, 1000.0, &[], target_minimum_health(5.0));
        assert!(rate.is_finite());
    }

    #[test]
    fn stable_hp_helpers_and_drain_span_spinner_scaling() {
        // Low HP (HP=0) boosts Ok/Meh recovery by 8x; misses are never scaled by mult_normal.
        let ok_hp0 = increase_for_stable(HitResult::Ok, false, false, 0.0, 1.5);
        assert!((ok_hp0 - 1.5 * 8.0 * 0.011).abs() < 1e-12);
        let meh_hp0 = increase_for_stable(HitResult::Meh, false, false, 0.0, 1.0);
        assert!((meh_hp0 - 8.0 * 0.002).abs() < 1e-12);
        let miss_hp5 = increase_for_stable(HitResult::Miss, false, false, 5.0, 2.0);
        assert!((miss_hp5 - (-0.125)).abs() < 1e-12);
        let spin_hp5 = increase_for_stable(HitResult::IgnoreHit, false, true, 5.0, 1.2);
        assert!((spin_hp5 - 1.2 * 0.0085).abs() < 1e-12);

        // Spinner ranges reduce drainable span to 0.25x during spinners while respecting breaks.
        let info = HealthInfo {
            drain_rate: 0.0002,
            drain_start: 0.0,
            drain_end: 5000.0,
            no_drain: vec![(2000.0, 2500.0)],
            spinner_ranges: vec![(1000.0, 3000.0)],
            events: Vec::new(),
            failed: false,
        };
        // [0, 4000]: 0..1000 (1000) + 1000..2000 (250) + 2000..2500 (0) + 2500..3000 (125) + 3000..4000 (1000) = 2375
        assert!((drain_span(&info, 0.0, 4000.0) - 2375.0).abs() < 1e-9);

        let objs = vec![
            StableHealthObject { start: 1000.0, end: 1000.0, slider_repeats: 0, slider_ticks: 0, spinner_spins: 0, is_combo_end: false },
            StableHealthObject { start: 1500.0, end: 2000.0, slider_repeats: 2, slider_ticks: 1, spinner_spins: 0, is_combo_end: true },
        ];
        let (drain, mn, mc) = compute_drain_rate_stable(&objs, 500.0, &[], 5.0);
        assert!(drain > 0.0 && mn >= 1.0 && mc >= 1.0);

        // Non-finite intervals in no_drain/spinner_ranges are skipped safely.
        let bad_info = HealthInfo {
            drain_rate: 0.0002,
            drain_start: 0.0,
            drain_end: 5000.0,
            no_drain: vec![(f64::NEG_INFINITY, 1000.0), (4000.0, f64::INFINITY)],
            spinner_ranges: vec![(f64::NAN, 2000.0)],
            events: Vec::new(),
            failed: false,
        };
        let span = drain_span(&bad_info, 1000.0, 2000.0);
        assert!(span.is_finite() && (span - 1000.0).abs() < 1e-9);

        // Break ending before object start keeps [break_end, obj_start] draining (danser-go v8+).
        let objs_gap = vec![
            StableHealthObject { start: 1000.0, end: 1000.0, slider_repeats: 0, slider_ticks: 0, spinner_spins: 0, is_combo_end: false },
            StableHealthObject { start: 10000.0, end: 10000.0, slider_repeats: 0, slider_ticks: 0, spinner_spins: 0, is_combo_end: true },
        ];
        let (drain_no_break, _, _) = compute_drain_rate_stable(&objs_gap, 500.0, &[], 5.0);
        let (drain_short_break, _, _) = compute_drain_rate_stable(&objs_gap, 500.0, &[(1500.0, 3000.0)], 5.0);
        let (drain_full_break, _, _) = compute_drain_rate_stable(&objs_gap, 500.0, &[(1500.0, 9500.0)], 5.0);
        assert!(drain_short_break > drain_no_break);
        assert!(drain_full_break > drain_short_break);

        // Pre-v8 beatmaps drain during [prev_end, break_start] as well as [break_end, obj_start],
        // so the solver yields a lower passive drain than v8+ when there is a pre-break gap.
        let (drain_v7, _, _) = compute_drain_rate_stable_for_version(&objs_gap, 500.0, &[(4000.0, 7000.0)], 5.0, 7);
        let (drain_v8, _, _) = compute_drain_rate_stable_for_version(&objs_gap, 500.0, &[(4000.0, 7000.0)], 5.0, 8);
        assert!(drain_v7 < drain_v8, "expected drain_v7 ({drain_v7}) < drain_v8 ({drain_v8})");
    }

    #[test]
    fn stable_hp_2015_skips_overkill_and_ignores_short_breaks() {
        // Short break (<= 650ms) must be ignored identically to a map with no breaks.
        let objs = vec![
            StableHealthObject { start: 1000.0, end: 1000.0, slider_repeats: 0, slider_ticks: 0, spinner_spins: 0, is_combo_end: false },
            StableHealthObject { start: 10000.0, end: 10000.0, slider_repeats: 0, slider_ticks: 0, spinner_spins: 0, is_combo_end: true },
        ];
        let (d_none, _, _) = compute_drain_rate_stable_with_options(&objs, 500.0, &[], 5.0, 14, false);
        let (d_short, _, _) = compute_drain_rate_stable_with_options(&objs, 500.0, &[(3000.0, 3650.0)], 5.0, 14, false);
        assert!((d_none - d_short).abs() < 1e-12, "650ms break must be ignored: {d_none} vs {d_short}");

        // Long slider that drains > 1.0 HP but refills via ticks/repeats:
        // modern stable triggers `hp_overkill` and lowers passive drain; 2015 skips it.
        let long_slider = vec![
            StableHealthObject { start: 1000.0, end: 1000.0, slider_repeats: 0, slider_ticks: 0, spinner_spins: 0, is_combo_end: false },
            StableHealthObject { start: 1500.0, end: 8000.0, slider_repeats: 20, slider_ticks: 20, spinner_spins: 0, is_combo_end: true },
        ];
        let (d_2015, _, _) = compute_drain_rate_stable_with_options(&long_slider, 500.0, &[], 10.0, 14, false);
        let (d_modern, _, _) = compute_drain_rate_stable_with_options(&long_slider, 500.0, &[], 10.0, 14, true);
        assert!(d_2015 >= d_modern, "expected 2015 drain ({d_2015}) >= modern overkill-guarded drain ({d_modern})");
    }

    #[test]
    fn stable_hp_era_separates_650ms_break_from_overkill() {
        let objs = vec![
            StableHealthObject { start: 1000.0, end: 1000.0, slider_repeats: 0, slider_ticks: 0, spinner_spins: 0, is_combo_end: false },
            StableHealthObject { start: 10000.0, end: 10000.0, slider_repeats: 0, slider_ticks: 0, spinner_spins: 0, is_combo_end: true },
        ];
        // No break vs exact 650ms break in 2015 (ignore_eq_650=true) vs 2016-2019.05.09 (ignore_eq_650=false, check_overkill=false).
        let (d_none, _, _) = compute_drain_rate_stable_for_era(&objs, 500.0, &[], 5.0, 14, true, false);
        let (d_2015, _, _) = compute_drain_rate_stable_for_era(&objs, 500.0, &[(3000.0, 3650.0)], 5.0, 14, true, false);
        let (d_2018, _, _) = compute_drain_rate_stable_for_era(&objs, 500.0, &[(3000.0, 3650.0)], 5.0, 14, false, false);
        assert!((d_none - d_2015).abs() < 1e-12, "2015 must ignore 650ms break");
        assert!(d_2018 > d_none, "2016-2019.05.09 must treat 650ms break as valid: {d_2018} vs {d_none}");
    }
}
