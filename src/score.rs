//! ScoreProcessor port: standardised score, combo, accuracy, hit events and
//! unstable rate, plus the "classic" score display conversion.

/// Port of `HitResult` (the subset reachable in osu!std).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HitResult {
    None,
    Miss,
    Meh,
    Ok,
    Good,
    Great,
    Perfect,
    LargeTickMiss,
    LargeTickHit,
    SmallTickMiss,
    SmallTickHit,
    SliderTailHit,
    SmallBonus,
    LargeBonus,
    IgnoreMiss,
    IgnoreHit,
}

pub mod hit_result_ext {
    use super::HitResult;

    pub fn increases_combo(r: HitResult) -> bool {
        affects_combo(r) && is_hit(r)
    }

    pub fn breaks_combo(r: HitResult) -> bool {
        affects_combo(r) && !is_hit(r)
    }

    pub fn affects_combo(r: HitResult) -> bool {
        matches!(
            r,
            HitResult::Miss
                | HitResult::Meh
                | HitResult::Ok
                | HitResult::Good
                | HitResult::Great
                | HitResult::Perfect
                | HitResult::LargeTickHit
                | HitResult::LargeTickMiss
                | HitResult::SliderTailHit
        )
    }

    pub fn affects_accuracy(r: HitResult) -> bool {
        is_scorable(r) && !is_bonus(r)
    }

    pub fn is_basic(r: HitResult) -> bool {
        is_scorable(r) && !is_tick(r) && !is_bonus(r)
    }

    pub fn is_tick(r: HitResult) -> bool {
        matches!(
            r,
            HitResult::LargeTickHit
                | HitResult::LargeTickMiss
                | HitResult::SmallTickHit
                | HitResult::SmallTickMiss
                | HitResult::SliderTailHit
        )
    }

    pub fn is_bonus(r: HitResult) -> bool {
        matches!(r, HitResult::SmallBonus | HitResult::LargeBonus)
    }

    pub fn is_miss(r: HitResult) -> bool {
        matches!(
            r,
            HitResult::IgnoreMiss | HitResult::Miss | HitResult::SmallTickMiss | HitResult::LargeTickMiss
        )
    }

    pub fn is_hit(r: HitResult) -> bool {
        !matches!(
            r,
            HitResult::None
                | HitResult::IgnoreMiss
                | HitResult::Miss
                | HitResult::SmallTickMiss
                | HitResult::LargeTickMiss
        )
    }

    pub fn is_scorable(r: HitResult) -> bool {
        // Note: IgnoreHit and IgnoreMiss are excluded.
        matches!(
            r,
            HitResult::Miss
                | HitResult::Meh
                | HitResult::Ok
                | HitResult::Good
                | HitResult::Great
                | HitResult::Perfect
                | HitResult::SmallTickHit
                | HitResult::SmallTickMiss
                | HitResult::LargeTickHit
                | HitResult::LargeTickMiss
                | HitResult::SmallBonus
                | HitResult::LargeBonus
                | HitResult::SliderTailHit
        )
    }

    /// `ScoreProcessor.GetBaseScoreForResult`.
    pub fn base_score(r: HitResult) -> f64 {
        match r {
            HitResult::SmallTickHit => 10.0,
            HitResult::LargeTickHit => 30.0,
            HitResult::SliderTailHit => 150.0,
            HitResult::Meh => 50.0,
            HitResult::Ok => 100.0,
            HitResult::Good => 200.0,
            HitResult::Great | HitResult::Perfect => 300.0,
            HitResult::SmallBonus => 10.0,
            HitResult::LargeBonus => 50.0,
            _ => 0.0,
        }
    }

    pub fn name(r: HitResult) -> &'static str {
        match r {
            HitResult::None => "none",
            HitResult::Miss => "miss",
            HitResult::Meh => "meh",
            HitResult::Ok => "ok",
            HitResult::Good => "good",
            HitResult::Great => "great",
            HitResult::Perfect => "perfect",
            HitResult::LargeTickMiss => "ltickmiss",
            HitResult::LargeTickHit => "ltick",
            HitResult::SmallTickMiss => "stickmiss",
            HitResult::SmallTickHit => "stick",
            HitResult::SliderTailHit => "tail",
            HitResult::SmallBonus => "sbonus",
            HitResult::LargeBonus => "lbonus",
            HitResult::IgnoreMiss => "ignoremiss",
            HitResult::IgnoreHit => "ignorehit",
        }
    }
}

/// A judgement definition (`Judgement` equivalent).
#[derive(Clone, Copy, Debug)]
pub struct Judgement {
    pub max_result: HitResult,
}

impl Judgement {
    /// `Judgement.MinResult` default switch.
    pub fn min_result(&self) -> HitResult {
        match self.max_result {
            HitResult::SmallBonus | HitResult::LargeBonus | HitResult::IgnoreHit => HitResult::IgnoreMiss,
            HitResult::SmallTickHit => HitResult::SmallTickMiss,
            HitResult::LargeTickHit => HitResult::LargeTickMiss,
            HitResult::SliderTailHit => HitResult::IgnoreMiss,
            _ => HitResult::Miss,
        }
    }
}

/// C# `Math.Round` (banker's rounding, MidpointRounding.ToEven).
pub fn round_to_even(v: f64) -> f64 {
    let r = v.round();
    if (v - v.trunc()).abs() == 0.5 {
        // Exactly midpoint: pick the even neighbour.
        let lower = v.floor();
        let upper = v.ceil();
        if lower as i64 % 2 == 0 {
            lower
        } else {
            upper
        }
    } else {
        r
    }
}

#[derive(Clone, Copy, Debug)]
pub struct HitEvent {
    pub time_offset: f64,
    pub gameplay_rate: f64,
    pub result: HitResult,
    /// Whether the source hit object has non-empty hit windows (UR filter).
    pub has_windows: bool,
    pub raw_time: f64,
}

pub struct ScoreProcessor {
    // Stored maxima (from autoplay simulation).
    maximum_base_score: f64,
    maximum_combo_portion: f64,
    maximum_accuracy_judgement_count: i64,
    pub maximum_total_score: i64,
    pub maximum_combo: i32,
    pub maximum_statistics: Vec<(HitResult, i32)>,

    // Current values.
    current_base_score: f64,
    current_maximum_base_score: f64,
    current_accuracy_judgement_count: i64,
    current_combo_portion: f64,
    current_bonus_portion: f64,
    pub combo: i32,
    pub highest_combo: i32,
    pub statistics: Vec<(HitResult, i32)>,
    pub hit_events: Vec<HitEvent>,

    pub score_multiplier: f64,

    // Real osu!stable ScoreV1 state (`danser-go` `scorev1.go`).
    use_score_v1: bool,
    score_v1: i64,
    score_mult_v1: f64,
    mod_mult_v1: f64,

    // Real osu!stable ScoreV2 state (`b20190513` / `danser-go` `scorev2.go`).
    use_stable_score_v2: bool,
    v2_combo_part: f64,
    v2_combo_part_max: f64,
    v2_bonus: f64,
    v2_raw_score: i64,
    v2_hits: i64,
    v2_max_hits: i64,
    score_v2_stable: i64,
}

/// osu!stable ScoreV1 mod multiplier (ported from `danser-go`
/// `app/beatmap/difficulty/difficulty.go:GetScoreMultiplierV1` and `mods.go`).
pub fn mod_multiplier_v1(mods: &crate::mods::Mods) -> f64 {
    let mut multiplier = 1.0;

    if mods.no_fail && !mods.score_v2 {
        multiplier *= 0.5;
    }
    if mods.easy {
        multiplier *= 0.5;
    }
    if mods.hard_rock {
        multiplier *= if mods.score_v2 { 1.10 } else { 1.06 };
    }
    if mods.relax || mods.autopilot {
        multiplier = 0.0;
    }
    if mods.spun_out {
        multiplier *= 0.9;
    }

    if mods.rate > 1.0 {
        let coeff = if mods.score_v2 { 0.40 } else { 0.24 };
        multiplier *= 1.0 + coeff * (mods.rate - 1.0);
    } else if mods.rate < 1.0 {
        if mods.rate >= 0.75 {
            multiplier *= 0.3 + 0.7 * (1.0 - (1.0 - mods.rate) / 0.25);
        } else {
            multiplier *= (0.3 * (1.0 - (0.75 - mods.rate) / 0.75)).max(0.0);
        }
    }

    if mods.hidden {
        multiplier *= 1.06;
    }
    if mods.flashlight {
        multiplier *= 1.12;
    }

    multiplier
}

impl ScoreProcessor {
    const COMBO_EXPONENT: f64 = 0.5;

    pub fn new(score_multiplier: f64) -> ScoreProcessor {
        ScoreProcessor {
            maximum_base_score: 0.0,
            maximum_combo_portion: 0.0,
            maximum_accuracy_judgement_count: 0,
            maximum_total_score: 0,
            maximum_combo: 0,
            maximum_statistics: Vec::new(),
            current_base_score: 0.0,
            current_maximum_base_score: 0.0,
            current_accuracy_judgement_count: 0,
            current_combo_portion: 0.0,
            current_bonus_portion: 0.0,
            combo: 0,
            highest_combo: 0,
            statistics: Vec::new(),
            hit_events: Vec::new(),
            score_multiplier,
            use_score_v1: false,
            score_v1: 0,
            score_mult_v1: 1.0,
            mod_mult_v1: 1.0,
            use_stable_score_v2: false,
            v2_combo_part: 0.0,
            v2_combo_part_max: 0.0,
            v2_bonus: 0.0,
            v2_raw_score: 0,
            v2_hits: 0,
            v2_max_hits: 0,
            score_v2_stable: 0,
        }
    }

    /// Enables real osu!stable ScoreV1 tracking with the beatmap difficulty
    /// multiplier (`score_mult_v1`) and mod multiplier (`mod_mult_v1`).
    pub fn configure_score_v1(&mut self, score_mult_v1: f64, mod_mult_v1: f64) {
        self.use_score_v1 = true;
        self.use_stable_score_v2 = false;
        self.score_mult_v1 = score_mult_v1;
        self.mod_mult_v1 = mod_mult_v1;
        self.score_v1 = 0;
    }

    /// Enables real osu!stable ScoreV2 tracking (`b20190513` / `danser-go` `scorev2.go`).
    pub fn configure_score_v2_stable(&mut self, combo_part_max: f64, max_hits: i64, mod_mult_v2: f64) {
        self.use_score_v1 = false;
        self.use_stable_score_v2 = true;
        self.mod_mult_v1 = mod_mult_v2;
        self.v2_combo_part_max = combo_part_max;
        self.v2_max_hits = max_hits;
        self.v2_combo_part = 0.0;
        self.v2_bonus = 0.0;
        self.v2_raw_score = 0;
        self.v2_hits = 0;
        self.score_v2_stable = 0;
    }

    pub fn score_v1(&self) -> i64 {
        self.score_v1
    }

    pub fn score_v2_stable(&self) -> i64 {
        self.score_v2_stable
    }

    fn bump(&mut self, result: HitResult, delta: i32) {
        for (r, c) in self.statistics.iter_mut() {
            if *r == result {
                *c += delta;
                return;
            }
        }
        if delta > 0 {
            self.statistics.push((result, delta));
        }
    }

    fn count(&self, result: HitResult) -> i32 {
        self.statistics
            .iter()
            .find(|(r, _)| *r == result)
            .map(|(_, c)| *c)
            .unwrap_or(0)
    }

    /// `ScoreProcessor.ApplyResultInternal`.
    pub fn apply_result(&mut self, judgement: Judgement, result: HitResult, raw_time: f64, time_offset: f64, has_windows: bool, gameplay_rate: f64) {
        self.apply_result_with_combo(judgement, result, raw_time, time_offset, has_windows, gameplay_rate, None);
    }

    /// Like [`ScoreProcessor::apply_result`], allowing callers to override
    /// whether `result` increments the combo counter (e.g. osu!stable classic
    /// sliders increment combo on head/tick/repeat/tail hits rather than on
    /// the slider body settlement).
    #[allow(clippy::too_many_arguments)]
    pub fn apply_result_with_combo(
        &mut self,
        judgement: Judgement,
        result: HitResult,
        raw_time: f64,
        time_offset: f64,
        has_windows: bool,
        gameplay_rate: f64,
        increases_combo_override: Option<bool>,
    ) {
        self.apply_result_detailed(
            judgement,
            result,
            raw_time,
            time_offset,
            has_windows,
            gameplay_rate,
            increases_combo_override,
            false,
        );
    }

    /// Full judgement application including `is_slider_tick` so osu!stable
    /// ScoreV1 can distinguish `SliderPoint` (+10) from `SliderStart`/
    /// `SliderRepeat` (+30).
    #[allow(clippy::too_many_arguments)]
    pub fn apply_result_detailed(
        &mut self,
        judgement: Judgement,
        result: HitResult,
        raw_time: f64,
        time_offset: f64,
        has_windows: bool,
        gameplay_rate: f64,
        increases_combo_override: Option<bool>,
        is_slider_tick: bool,
    ) {
        use hit_result_ext::*;

        // `danser-go` `scorev1.go:41-59`: update ScoreV1 BEFORE updating combo.
        if self.use_score_v1 {
            let combo_before = (self.combo - 1).max(0) as f64;
            match result {
                HitResult::LargeTickHit => {
                    self.score_v1 += if is_slider_tick { 10 } else { 30 };
                }
                HitResult::SmallTickHit | HitResult::SliderTailHit => {
                    self.score_v1 += 30;
                }
                HitResult::SmallBonus => {
                    self.score_v1 += 100;
                }
                HitResult::LargeBonus => {
                    self.score_v1 += 1100;
                }
                HitResult::Great | HitResult::Ok | HitResult::Meh => {
                    let inc = match result {
                        HitResult::Great => 300i64,
                        HitResult::Ok => 100i64,
                        HitResult::Meh => 50i64,
                        _ => 0i64,
                    };
                    let combined_mult = self.score_mult_v1 * self.mod_mult_v1;
                    self.score_v1 += inc + (combo_before * ((inc / 25) as f64 * combined_mult)) as i64;
                }
                _ => {}
            }
        }

        let inc = increases_combo_override.unwrap_or_else(|| increases_combo(result));
        if inc {
            self.combo += 1;
        } else if breaks_combo(result) {
            self.combo = 0;
        }
        self.highest_combo = self.highest_combo.max(self.combo);

        // `b20190513` ScoreV2 (`#=zw6SFAWaf2iqGQk49EQ52vFOEo8zYn8z7kn$zQNaH3az__O1g0Q==` /
        // `danser-go` `scorev2.go`): update AFTER combo update.
        if self.use_stable_score_v2 {
            let score_val: i64 = match result {
                HitResult::LargeTickHit => if is_slider_tick { 10 } else { 30 },
                HitResult::SmallTickHit | HitResult::SliderTailHit => 30,
                HitResult::Meh => 50,
                HitResult::Ok => 100,
                HitResult::Great | HitResult::Perfect => 300,
                HitResult::SmallBonus => 100,
                HitResult::LargeBonus => 500,
                _ => 0,
            };

            if is_bonus(result) {
                self.v2_bonus += score_val as f64;
            } else {
                self.v2_combo_part += score_val as f64 * (1.0 + self.combo as f64 / 10.0);
            }

            if matches!(result, HitResult::Great | HitResult::Ok | HitResult::Meh | HitResult::Miss) {
                self.v2_raw_score += score_val;
                self.v2_hits += 1;
            }

            if self.v2_max_hits > 0 {
                let combo_part = if self.v2_combo_part_max > 0.0 {
                    (self.v2_combo_part / self.v2_combo_part_max) * 700_000.0
                } else {
                    0.0
                };
                let acc_f32: f32 = if self.v2_hits > 0 {
                    self.v2_raw_score as f32 / (self.v2_hits * 300) as f32
                } else {
                    1.0
                };
                let acc_part = (acc_f32 as f64).powi(10)
                    * (self.v2_hits as f64 / self.v2_max_hits as f64)
                    * 300_000.0;
                self.score_v2_stable =
                    round_to_even((combo_part + acc_part + self.v2_bonus) * self.mod_mult_v1) as i64;
            }
        }

        if affects_accuracy(judgement.max_result) {
            self.current_maximum_base_score += base_score(judgement.max_result);
            self.current_accuracy_judgement_count += 1;
        }
        if affects_accuracy(result) {
            self.current_base_score += base_score(result);
        }

        if is_bonus(result) {
            self.current_bonus_portion += base_score(result);
        } else if is_scorable(result) {
            self.current_combo_portion += base_score(judgement.max_result)
                * (self.combo as f64).powf(Self::COMBO_EXPONENT);
        }

        self.bump(result, 1);

        self.hit_events.push(HitEvent {
            time_offset,
            gameplay_rate,
            result,
            has_windows,
            raw_time,
        });
    }

    pub fn accuracy(&self) -> f64 {
        if self.current_maximum_base_score > 0.0 {
            self.current_base_score / self.current_maximum_base_score
        } else {
            1.0
        }
    }

    /// osu!stable (classic) accuracy formula: counts only basic object
    /// judgements (`300 / 100 / 50 / miss`), excluding slider ticks/tails.
    pub fn classic_accuracy(&self) -> f64 {
        let n300 = self.count(HitResult::Great) as f64;
        let n100 = self.count(HitResult::Ok) as f64;
        let n50 = self.count(HitResult::Meh) as f64;
        let nmiss = self.count(HitResult::Miss) as f64;
        let total = n300 + n100 + n50 + nmiss;
        if total > 0.0 {
            (300.0 * n300 + 100.0 * n100 + 50.0 * n50) / (300.0 * total)
        } else {
            1.0
        }
    }

    fn combo_progress(&self) -> f64 {
        if self.maximum_combo_portion > 0.0 {
            self.current_combo_portion / self.maximum_combo_portion
        } else {
            1.0
        }
    }

    fn accuracy_progress(&self) -> f64 {
        if self.maximum_accuracy_judgement_count > 0 {
            self.current_accuracy_judgement_count as f64 / self.maximum_accuracy_judgement_count as f64
        } else {
            1.0
        }
    }

    fn compute_total_score_without_mods(&self) -> f64 {
        let accuracy = self.accuracy();
        500000.0 * accuracy * self.combo_progress()
            + 500000.0 * accuracy.powi(5) * self.accuracy_progress()
            + self.current_bonus_portion
    }

    /// `TotalScoreWithoutMods`.
    pub fn total_score_without_mods(&self) -> i64 {
        round_to_even(self.compute_total_score_without_mods()) as i64
    }

    /// `TotalScore` = round(without_mods * multiplier).
    pub fn total_score(&self) -> i64 {
        round_to_even(self.total_score_without_mods() as f64 * self.score_multiplier) as i64
    }

    /// Store the maxima after an autoplay simulation run.
    pub fn store_maxima(&mut self) {
        self.maximum_base_score = self.current_base_score;
        self.maximum_combo_portion = self.current_combo_portion;
        self.maximum_accuracy_judgement_count = self.current_accuracy_judgement_count;
        self.maximum_statistics = self.statistics.clone();
        self.maximum_total_score = self.total_score();
        self.maximum_combo = self.highest_combo;
    }

    /// Reset current values (keeping maxima).
    pub fn reset(&mut self) {
        self.current_base_score = 0.0;
        self.current_maximum_base_score = 0.0;
        self.current_accuracy_judgement_count = 0;
        self.current_combo_portion = 0.0;
        self.current_bonus_portion = 0.0;
        self.combo = 0;
        self.highest_combo = 0;
        self.statistics.clear();
        self.hit_events.clear();
        self.score_v1 = 0;
        self.v2_combo_part = 0.0;
        self.v2_bonus = 0.0;
        self.v2_raw_score = 0;
        self.v2_hits = 0;
        self.score_v2_stable = 0;
    }

    pub fn get_count(&self, result: HitResult) -> i32 {
        self.count(result)
    }

    /// Sum of basic judgements in maximum statistics (for classic display).
    fn maximum_basic_object_count(&self) -> f64 {
        use hit_result_ext::is_basic;
        self.maximum_statistics
            .iter()
            .filter(|(r, _)| is_basic(*r))
            .map(|(_, c)| *c as f64)
            .sum()
    }

    /// Returns real osu!stable ScoreV2/ScoreV1 when configured (legacy replays), or
    /// `ScoreInfoExtensions.GetDisplayScore` classic conversion for lazer.
    pub fn classic_display_score(&self) -> i64 {
        if self.use_stable_score_v2 {
            return self.score_v2_stable;
        }
        if self.use_score_v1 {
            return self.score_v1;
        }
        let object_count = self.maximum_basic_object_count();
        round_to_even((object_count * object_count * 32.57 + 100000.0) * self.total_score() as f64 / 1000000.0) as i64
    }

    /// Unstable rate via Welford's online algorithm (`HitEventExtensions`).
    pub fn unstable_rate(&self) -> Option<f64> {
        let mut event_count = 0u64;
        let mut mean = 0.0f64;
        let mut sum_of_squares = 0.0f64;

        for e in &self.hit_events {
            // AffectsUnstableRate: hit windows non-empty && IsHit.
            if !e.has_windows || !hit_result_ext::is_hit(e.result) {
                continue;
            }

            event_count += 1;
            // `HitEventExtensions.CalculateUnstableRate` divides `TimeOffset`
            // (beatmap ms on the gameplay clock) by `GameplayRate` so UR is in
            // real wall-clock ms (converted UR: DT 1.5x divides by 1.5, HT
            // 0.75x divides by 0.75).
            let rate = if e.gameplay_rate.is_finite() && e.gameplay_rate > 0.0 {
                e.gameplay_rate
            } else {
                1.0
            };
            let current_value = e.time_offset / rate;
            let next_mean = mean + (current_value - mean) / event_count as f64;
            sum_of_squares += (current_value - mean) * (current_value - next_mean);
            mean = next_mean;
        }

        if event_count == 0 {
            None
        } else {
            Some(10.0 * (sum_of_squares / event_count as f64).sqrt())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unstable_rate_divides_by_gameplay_rate_like_lazer() {
        // Matches `UnstableRateTest.TestStaticRateChange`:
        // offsets [-150, -150, +150, +150] at 1.5x -> real offsets ±100 -> UR = 1000.
        let mut sp = ScoreProcessor::new(1.0);
        let j = Judgement { max_result: HitResult::Great };
        for (i, off) in [-150.0, -150.0, 150.0, 150.0].into_iter().enumerate() {
            sp.apply_result(j, HitResult::Great, (i as f64) * 100.0, off, true, 1.5);
        }
        let ur = sp.unstable_rate().unwrap();
        assert!((ur - 1000.0).abs() < 1e-9, "DT 1.5x UR should be 1000, got {ur}");

        // Matches `UnstableRateTest.TestDynamicRateChange`:
        // (-50/0.5, +75/0.75, -100/1.0, +125/1.25) = (-100, +100, -100, +100) -> UR = 1000.
        let mut sp2 = ScoreProcessor::new(1.0);
        for (i, (off, rate)) in [(-50.0, 0.5), (75.0, 0.75), (-100.0, 1.0), (125.0, 1.25)]
            .into_iter()
            .enumerate()
        {
            sp2.apply_result(j, HitResult::Great, (i as f64) * 100.0, off, true, rate);
        }
        let ur2 = sp2.unstable_rate().unwrap();
        assert!((ur2 - 1000.0).abs() < 1e-9, "dynamic rate UR should be 1000, got {ur2}");

        // Classic slider heads (`LargeTickHit` with `has_windows = true`) count;
        // misses and empty-window hits do not.
        let mut sp3 = ScoreProcessor::new(1.0);
        let j_cl = Judgement { max_result: HitResult::LargeTickHit };
        sp3.apply_result(j_cl, HitResult::LargeTickHit, 100.0, -30.0, true, 1.5);
        sp3.apply_result(j_cl, HitResult::LargeTickHit, 200.0, 30.0, true, 1.5);
        sp3.apply_result(j, HitResult::Miss, 300.0, 200.0, true, 1.5);
        sp3.apply_result(j_cl, HitResult::LargeTickHit, 400.0, 200.0, false, 1.5);
        let ur3 = sp3.unstable_rate().unwrap();
        assert!((ur3 - 200.0).abs() < 1e-9, "CL head DT 1.5x UR should be 200, got {ur3}");
    }

    #[test]
    fn classic_accuracy_excludes_slider_ticks_and_tails() {
        let mut sp = ScoreProcessor::new(1.0);
        assert_eq!(sp.classic_accuracy(), 1.0);
        assert_eq!(sp.accuracy(), 1.0);

        let j_basic = Judgement { max_result: HitResult::Great };
        let j_ltick = Judgement { max_result: HitResult::LargeTickHit };
        let j_stick = Judgement { max_result: HitResult::SmallTickHit };

        sp.apply_result(j_basic, HitResult::Great, 100.0, 0.0, true, 1.0);
        sp.apply_result(j_basic, HitResult::Ok, 200.0, 0.0, true, 1.0);
        sp.apply_result(j_ltick, HitResult::LargeTickHit, 250.0, 0.0, false, 1.0);
        sp.apply_result(j_stick, HitResult::SmallTickHit, 300.0, 0.0, false, 1.0);

        let expected_classic = (300.0 + 100.0) / (300.0 * 2.0);
        let expected_lazer = (300.0 + 100.0 + 30.0 + 10.0) / (300.0 + 300.0 + 30.0 + 10.0);
        assert!((sp.classic_accuracy() - expected_classic).abs() < 1e-12);
        assert!((sp.accuracy() - expected_lazer).abs() < 1e-12);
        assert!(sp.accuracy() > sp.classic_accuracy());
    }

    #[test]
    fn score_v1_applies_raw_hits_and_combo_multiplied_base_hits() {
        let mut sp = ScoreProcessor::new(1.0);
        sp.configure_score_v1(4.0, 1.0);
        let j_great = Judgement { max_result: HitResult::Great };
        let j_tick = Judgement { max_result: HitResult::LargeTickHit };
        let j_bonus = Judgement { max_result: HitResult::SmallBonus };

        // Object 1: Great at combo=0 -> combo_before=0 -> +300 (combo becomes 1).
        sp.apply_result_detailed(j_great, HitResult::Great, 0.0, 0.0, true, 1.0, None, false);
        assert_eq!(sp.score_v1(), 300);

        // Slider head (raw +30, combo 1->2), tick (raw +10, combo 2->3).
        sp.apply_result_detailed(j_tick, HitResult::LargeTickHit, 100.0, 0.0, true, 1.0, None, false);
        sp.apply_result_detailed(j_tick, HitResult::LargeTickHit, 200.0, 0.0, false, 1.0, None, true);
        assert_eq!(sp.score_v1(), 340);

        // Object 2: Great at combo=3 -> combo_before=2 -> 300 + trunc(300 * 2 * 4 * 1 / 25) = 396.
        sp.apply_result_detailed(j_great, HitResult::Great, 300.0, 0.0, true, 1.0, None, false);
        assert_eq!(sp.score_v1(), 736);

        // Spinner bonus points (+100, +1100) do not scale with combo/mods.
        sp.apply_result_detailed(j_bonus, HitResult::SmallBonus, 400.0, 0.0, false, 1.0, None, false);
        sp.apply_result_detailed(Judgement { max_result: HitResult::LargeBonus }, HitResult::LargeBonus, 500.0, 0.0, false, 1.0, None, false);
        assert_eq!(sp.score_v1(), 1936);
        assert_eq!(sp.classic_display_score(), 1936);

        // Check mod multipliers (HD=1.06, DT=1.12, HR=1.06, HT=0.3, RX=0).
        let hddt = crate::mods::Mods::from_legacy(
            crate::mods::legacy_bits::HIDDEN | crate::mods::legacy_bits::DOUBLETIME,
            true,
        ).unwrap();
        assert!((mod_multiplier_v1(&hddt) - 1.06 * 1.12).abs() < 1e-12);
        let ht = crate::mods::Mods::from_legacy(crate::mods::legacy_bits::HALFTIME, true).unwrap();
        assert!((mod_multiplier_v1(&ht) - 0.3).abs() < 1e-12);
        let rx = crate::mods::Mods::from_legacy(crate::mods::legacy_bits::RELAX, true).unwrap();
        assert_eq!(mod_multiplier_v1(&rx), 0.0);
    }

    #[test]
    fn single_pass_score_multiplier_avoids_double_rounding_for_tc_and_bl() {
        // 975_125 * 1.10 = 1_072_637.5 -> round_to_even = 1_072_638
        // 1_072_638 * 1.02 = 1_094_090.76 -> .round() = 1_094_091 (wrong)
        // Single pass: 975_125 * 1.122 = 1_094_090.25 -> round_to_even = 1_094_090 (exact)
        let mut sp = ScoreProcessor::new(1.10);
        sp.maximum_combo_portion = 1.0;
        sp.current_combo_portion = 1.0;
        sp.maximum_accuracy_judgement_count = 1;
        sp.current_accuracy_judgement_count = 1;
        sp.current_bonus_portion = -24_875.0;
        sp.statistics.push((HitResult::Great, 1));
        sp.maximum_statistics.push((HitResult::Great, 1));

        assert_eq!(sp.total_score_without_mods(), 975_125);
        assert_eq!(sp.total_score(), 1_072_638);
        assert_eq!((sp.total_score() as f64 * 1.02).round() as i64, 1_094_091);

        sp.score_multiplier = 1.10 * 1.02;
        assert_eq!(sp.total_score(), 1_094_090);
        let expected_classic = round_to_even(
            (1.0 * 1.0 * 32.57 + 100_000.0) * 1_094_090.0 / 1_000_000.0,
        ) as i64;
        assert_eq!(sp.classic_display_score(), expected_classic);
    }

    #[test]
    fn score_v2_stable_combo_acc_bonus_and_mod_multipliers() {
        use crate::mods::legacy_bits;
        use crate::mods::Mods;

        // Beatmap: 1 circle + 1 slider (head+tail, 1 inner tick) + 1 spinner.
        let mut combo = 0i64;
        let mut combo_part_max = 0.0f64;
        // Circle
        combo += 1;
        combo_part_max += 300.0 * (1.0 + combo as f64 / 10.0);
        // Slider: head + tail (30 each), 1 inner tick (10), body (300, hold)
        for _ in 0..2 {
            combo += 1;
            combo_part_max += 30.0 * (1.0 + combo as f64 / 10.0);
        }
        combo += 1;
        combo_part_max += 10.0 * (1.0 + combo as f64 / 10.0);
        combo_part_max += 300.0 * (1.0 + combo as f64 / 10.0);
        // Spinner
        combo += 1;
        combo_part_max += 300.0 * (1.0 + combo as f64 / 10.0);
        let max_hits = 3i64;

        // Exact match with `b20190513` `RulesetOsu.CalculateDrainRate` / `danser-go` `scorev2.go`:
        // `combo_part_max` emits head+repeats+tail (30) before inner ticks (10).
        let run_ss = |bits: u32, with_bonus: bool, real_order: bool| {
            let mods = Mods::from_legacy(bits | legacy_bits::SCOREV2, true).unwrap();
            let mult = mod_multiplier_v1(&mods);
            let mut sp = ScoreProcessor::new(1.0);
            sp.configure_score_v2_stable(combo_part_max, max_hits, mult);
            let j_g = Judgement { max_result: HitResult::Great };
            let j_lt = Judgement { max_result: HitResult::LargeTickHit };
            let j_st = Judgement { max_result: HitResult::SmallTickHit };
            let j_sb = Judgement { max_result: HitResult::SmallBonus };
            let j_lb = Judgement { max_result: HitResult::LargeBonus };
            sp.apply_result_detailed(j_g, HitResult::Great, 0.0, 0.0, true, 1.0, Some(true), false);
            sp.apply_result_detailed(j_lt, HitResult::LargeTickHit, 100.0, 0.0, true, 1.0, Some(true), false);
            if real_order {
                sp.apply_result_detailed(j_lt, HitResult::LargeTickHit, 200.0, 0.0, false, 1.0, Some(true), true);
                sp.apply_result_detailed(j_st, HitResult::SmallTickHit, 300.0, 0.0, false, 1.0, Some(true), false);
            } else {
                sp.apply_result_detailed(j_st, HitResult::SmallTickHit, 300.0, 0.0, false, 1.0, Some(true), false);
                sp.apply_result_detailed(j_lt, HitResult::LargeTickHit, 200.0, 0.0, false, 1.0, Some(true), true);
            }
            sp.apply_result_detailed(j_g, HitResult::Great, 300.0, 0.0, false, 1.0, Some(false), false);
            if with_bonus {
                sp.apply_result_detailed(j_sb, HitResult::SmallBonus, 400.0, 0.0, false, 1.0, Some(false), false);
                sp.apply_result_detailed(j_lb, HitResult::LargeBonus, 500.0, 0.0, false, 1.0, Some(false), false);
            }
            sp.apply_result_detailed(j_g, HitResult::Great, 600.0, 0.0, false, 1.0, Some(true), false);
            sp
        };

        assert_eq!(run_ss(0, false, false).classic_display_score(), 1_000_000);
        assert_eq!(run_ss(legacy_bits::DOUBLETIME, false, false).classic_display_score(), 1_200_000);
        assert_eq!(run_ss(legacy_bits::HARDROCK, false, false).classic_display_score(), 1_100_000);
        assert_eq!(run_ss(legacy_bits::NOFAIL, false, false).classic_display_score(), 1_000_000);
        assert_eq!(run_ss(legacy_bits::EASY, false, false).classic_display_score(), 500_000);

        // Real play order (`head -> tick -> tail`) reproduces osu!stable's slight SS overshoot
        // caused by `CalculateDrainRate` applying all 30pt repeats before 10pt inner ticks.
        assert_eq!(run_ss(0, false, true).score_v2_stable(), 1_001_086);

        // Spinner bonus: SmallBonus = +100, LargeBonus = +500 (not +1100), scaled by mod mult.
        assert_eq!(run_ss(0, true, false).score_v2_stable(), 1_000_600);
        assert_eq!(run_ss(legacy_bits::DOUBLETIME, true, false).score_v2_stable(), 1_200_720);

        // Non-SS check: 1 Ok (100) + 1 Great (300) + 1 Great (300) with f32 acc^10.
        let mut sp = ScoreProcessor::new(1.0);
        sp.configure_score_v2_stable(combo_part_max, max_hits, 1.0);
        let j_g = Judgement { max_result: HitResult::Great };
        let j_lt = Judgement { max_result: HitResult::LargeTickHit };
        let j_st = Judgement { max_result: HitResult::SmallTickHit };
        sp.apply_result_detailed(j_g, HitResult::Ok, 0.0, 0.0, true, 1.0, Some(true), false);
        sp.apply_result_detailed(j_lt, HitResult::LargeTickHit, 100.0, 0.0, true, 1.0, Some(true), false);
        sp.apply_result_detailed(j_st, HitResult::SmallTickHit, 300.0, 0.0, false, 1.0, Some(true), false);
        sp.apply_result_detailed(j_lt, HitResult::LargeTickHit, 200.0, 0.0, false, 1.0, Some(true), true);
        sp.apply_result_detailed(j_g, HitResult::Great, 300.0, 0.0, false, 1.0, Some(false), false);
        sp.apply_result_detailed(j_g, HitResult::Great, 600.0, 0.0, false, 1.0, Some(true), false);
        let expected_combo_part = combo_part_max - 200.0 * 1.1;
        let acc_f32 = 700.0f32 / 900.0f32;
        let expected = round_to_even(
            (expected_combo_part / combo_part_max) * 700_000.0
                + (acc_f32 as f64).powi(10) * 300_000.0,
        ) as i64;
        assert_eq!(sp.score_v2_stable(), expected);
    }
}
