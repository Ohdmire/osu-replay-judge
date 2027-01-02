use osu_replay_judge::{
    beatmap,
    engine::{Engine, InputBlockMode},
    mods::{legacy_bits, Mods},
    process, replay, score::hit_result_ext, score::HitResult,
};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: osu_replay_judge <beatmap.osu> [<replay.osr>] [--auto] [--mods <bits>] [--mode classic|lazer] [--al|--sg] [--timeline <file>] [--json]");
        std::process::exit(2);
    }

    let beatmap_path = &args[1];
    let mut replay_path: Option<String> = None;
    let mut auto_mode = false;
    let mut mod_bits_override: Option<u32> = None;
    let mut force_mode: Option<String> = None;
    let mut input_block_al = false;
    let mut input_block_sg = false;
    let mut timeline_path: Option<String> = None;
    let mut json = false;

    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--auto" => auto_mode = true,
            "--mods" => {
                i += 1;
                mod_bits_override = args.get(i).and_then(|s| s.parse::<u32>().ok());
            }
            "--mode" => {
                i += 1;
                force_mode = args.get(i).cloned();
            }
            "--al" => input_block_al = true,
            "--sg" => input_block_sg = true,
            "--timeline" => {
                i += 1;
                timeline_path = args.get(i).cloned();
            }
            "--json" => json = true,
            arg if !arg.starts_with("--") && replay_path.is_none() => {
                replay_path = Some(arg.to_string());
            }
            other => {
                eprintln!("unknown argument: {}", other);
                std::process::exit(2);
            }
        }
        i += 1;
    }

    if input_block_al && input_block_sg {
        eprintln!("error: --al and --sg are mutually exclusive");
        std::process::exit(2);
    }

    if !auto_mode && replay_path.is_none() {
        eprintln!("usage: osu_replay_judge <beatmap.osu> <replay.osr> [--mode classic|lazer] [--al|--sg] [--timeline <file>] [--json]");
        std::process::exit(2);
    }

    let beatmap_content = match std::fs::read_to_string(beatmap_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: cannot read beatmap: {}", e);
            std::process::exit(1);
        }
    };

    let map = match beatmap::decode(&beatmap_content) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("error: cannot decode beatmap: {}", e);
            std::process::exit(1);
        }
    };

    let (player_name, header_version, header_timestamp, header_mods, header_score, header_combo, h300, h100, h50, hmiss, frames) =
        if let Some(ref rpath) = replay_path {
            let rep = match replay::decode_file(rpath, map.version) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("error: cannot decode replay: {}", e);
                    std::process::exit(1);
                }
            };
            (
                rep.header.player_name,
                rep.header.version,
                rep.header.timestamp,
                mod_bits_override.unwrap_or(rep.header.mods),
                rep.header.total_score,
                rep.header.max_combo,
                rep.header.count300,
                rep.header.count100,
                rep.header.count50,
                rep.header.misses,
                rep.frames,
            )
        } else {
            let bits = mod_bits_override.unwrap_or(0) | legacy_bits::AUTO;
            ("Autoplay".to_string(), 30_000_019, 0, bits, 0, 0, 0, 0, 0, 0, Vec::new())
        };

    let is_legacy_score = (header_version as i64) < 30_000_000;
    let classic = match force_mode.as_deref() {
        Some("classic") => true,
        Some("lazer") => false,
        _ => is_legacy_score,
    };

    let mods = match Mods::from_legacy(header_mods, classic) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("error: {}", e);
            std::process::exit(1);
        }
    };

    let difficulty = process::apply_difficulty_mods(map.difficulty, mods.hard_rock, mods.easy);
    let processed = process::process(&map, difficulty, classic, mods.hard_rock);

    let input_block = if input_block_al {
        InputBlockMode::Alternate
    } else if input_block_sg {
        InputBlockMode::SingleTap
    } else {
        InputBlockMode::None
    };

    let mut engine = Engine::new(processed, &mods);
    engine.set_input_block_mode(input_block);
    engine.set_base_difficulty(map.difficulty.hp, map.difficulty.od, map.difficulty.cs);
    engine.set_base_ar(map.difficulty.ar);
    engine.set_legacy_replay_info(header_version, header_timestamp);
    engine.run(&frames);

    let score = &engine.score;

    // Validation against the replay header (meaningful for classic mode /
    // stable replays).
    let n300 = score.get_count(HitResult::Great);
    let n100 = score.get_count(HitResult::Ok);
    let n50 = score.get_count(HitResult::Meh);
    let nmiss = score.get_count(HitResult::Miss);
    let stable_slider_breaks = engine.stable_slider_breaks();

    if json {
        println!("{{");
        println!("  \"player\": {:?},", player_name);
        println!("  \"mods\": {:?},", mods.describe());
        println!("  \"mode\": {:?},", if classic { "classic" } else { "lazer" });
        println!("  \"total_score\": {},", score.total_score());
        println!("  \"classic_display_score\": {},", score.classic_display_score());
        println!("  \"max_combo\": {},", score.highest_combo);
        println!("  \"accuracy\": {},", engine.display_accuracy());
        match score.unstable_rate() {
            Some(ur) => println!("  \"unstable_rate\": {},", ur),
            None => println!("  \"unstable_rate\": null,"),
        }
        println!("  \"counts\": {{ \"300\": {}, \"100\": {}, \"50\": {}, \"miss\": {}, \"stable_slider_breaks\": {} }},", n300, n100, n50, nmiss, stable_slider_breaks);
        println!("  \"replay_header\": {{ \"score\": {}, \"max_combo\": {}, \"300\": {}, \"100\": {}, \"50\": {}, \"miss\": {} }},",
            header_score, header_combo, h300, h100, h50, hmiss);
        println!("  \"events\": {}", score.hit_events.len());
        println!("}}");
    } else {
        println!("=== osu! replay judgement ({} mode) ===", if classic { "classic" } else { "lazer" });
        println!("player: {}", player_name);
        println!("mods:   {} (rate {}x, score multiplier {:.4})", mods.describe(), mods.rate, mods.score_multiplier_v2());
        println!();
        println!("total score (standardised): {}", score.total_score());
        println!("total score (classic view): {}", score.classic_display_score());
        println!("max combo: {}", score.highest_combo);
        println!("accuracy:  {:.6}%", engine.display_accuracy() * 100.0);
        match score.unstable_rate() {
            Some(ur) => println!("unstable rate: {:.4}", ur),
            None => println!("unstable rate: n/a"),
        }
        println!("counts: 300={} 100={} 50={} miss={} stable_slider_breaks={}", n300, n100, n50, nmiss, stable_slider_breaks);
        println!();
        println!("--- replay header (stable record) ---");
        println!(
            "score={} combo={} 300={} 100={} 50={} miss={}",
            header_score, header_combo, h300, h100, h50, hmiss
        );
    }

    if let Some(path) = timeline_path {
        let mut out = String::from("time\tobject\tlabel\tresult\tcombo\tscore\tclassic_score\taccuracy\tunstable_rate\toffset\n");
        for e in &engine.timeline {
            out.push_str(&format!(
                "{:.4}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.6}\t{}\t{:.4}\n",
                e.time,
                e.object_index,
                e.label,
                hit_result_ext::name(e.result),
                e.combo,
                e.score,
                e.classic_score,
                e.accuracy,
                e.unstable_rate.map(|v| format!("{:.4}", v)).unwrap_or_else(|| "n/a".into()),
                e.time_offset,
            ));
        }
        if let Err(e) = std::fs::write(&path, out) {
            eprintln!("error: cannot write timeline: {}", e);
            std::process::exit(1);
        }
        if !json {
            eprintln!("timeline written to {}", path);
        }
    }
}
