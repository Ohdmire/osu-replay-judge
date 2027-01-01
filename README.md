# osu-replay-judge

[![Rust](https://img.shields.io/badge/rust-2024%20edition-orange.svg)](Cargo.toml)
[![Validation](https://img.shields.io/badge/harness%20validation-167%20cases%20%7C%20167%20result--exact-brightgreen.svg)](TESTING.md)

用 Rust 实现的 osu!standard 回放判定模拟器。Lazer 模式对照 [osu!lazer](https://github.com/ppy/osu)（`78282ec7ff`），Classic / osu!stable 路径参考 [danser-go](https://github.com/Wieku/danser-go) 的 `processStable` / `processTicksStable`。输入 `.osu` 与 `.osr`（或 `--auto`），输出逐事件判定、combo、分数、准确率和 UR。

## 用法

```sh
osu_replay_judge <beatmap.osu> [<replay.osr>] [--auto] [--mods <bits>] [--mode classic|lazer] [--al|--sg] [--timeline <out.tsv>] [--json]
```

- `--auto`：按谱面生成 Autoplay 回放。
- `--mods <bits>`：覆盖 legacy mod 位标志。
- `--mode <classic|lazer>`：默认按回放版本自动判断（`version < 30000000` 走 Classic）。
- `--al` / `--sg`：启用 `Alternate` / `Single Tap` 输入拦截（互斥，仅 lazer 模式生效）。
- `--timeline <out.tsv>`：导出逐事件 TSV。
- `--json`：输出 JSON 摘要（含 `standardised` 与 `classic` 分数）。

## 安装

```sh
cargo install --git https://github.com/Ohdmire/osu-replay-judge
# 或本地编译
cargo build --release
```

## 支持范围

- **谱面**：v4 ~ v14 与 lazer 格式（v128+）。
- **回放与 Mod**：stable / lazer 原生回放，支持 `DT/NC/HT/HR/EZ/HD/FL/RX/AP/AT/SO/SD/PF/NF` 以及 `AL/SG`（`InputBlockingMod`），并提供 `Engine::set_score_multiplier` 供宿主传入 `TC/BL` 倍率。
- **不实现**：PP 计算（由下游 `rosu-pp` 处理）。
- **旧版 lazer 与 `.osr` 边界说明**：Lazer 判定窗口按现行版本（`2025.710.0-lazer` / commit `0f078ee5` 起引入的 `floor(...) - 0.5`）实现；早于该版本的旧 lazer 回放（通常 `version <= 30000016` 且时间戳早于 `2025-07-10`，或尾部 `SoloScoreInfo` 中 `client_version` 为空/早于 `2025.710.0`）沿用旧窗口，整数毫秒边界音符可能差 300/100，不做历史版本分支兼容。另因 `.osr` 60Hz 光标采样与整数毫秒量化，极少数亚像素/亚毫秒滑条尾边界无法仅凭 `.osr` 还原实机高帧率状态。

## 核心特性

- **Lazer 帧稳定循环**：复刻 `FrameStabilityContainer` + `FramedReplayInputHandler` 的 60fps 参考时钟网格、速率缩放、1ms 滑条子步进与光标插值。
- **Stable 判定路径**：Classic 模式仅在真实 `.osr` 关键帧判定，按整数截断计算滑条尾 `max(start + dur/2, end - 36)` 与 `processTicksStable` 单点判定。
- **输入拦截与音锁**：实现 `LegacyHitPolicy`、`StartTimeOrderedHitPolicy`（含 `Engine::shakes`）与 `InputBlockingMod`（`AL/SG` 非玩法时段重置、`Slider`/`Spinner` 空判定窗口、被拦截按键记录在 `Engine::blocked_presses` 且保留按住状态供滑条/转盘跟踪）。
- **物件与计分**：圆、滑条、转盘、`RX/AP/AT/SO`，以及 `ScoreProcessor`（combo、acc、V2 倍率、增量 UR）和双路径 `HealthProcessor`。

## 模块结构

```text
src/
├── main.rs          CLI
├── engine.rs        判定引擎（帧稳定循环、hit policy、AL/SG 输入拦截、RX/AP/SO）
├── stable_slider.rs Classic 滑条曲线与尾判定时间计算
├── auto.rs          Autoplay 回放生成器
├── score.rs         ScoreProcessor（分数/combo/acc/UR）+ classic 显示分
└── health.rs        HealthProcessor（lazer / classic 血量与 drain rate 求解）
```

解析、曲线数学与堆叠后处理由 [osu-parse](https://github.com/Ohdmire/osu-parse) 提供并直接 re-export。

## 验证

- 单元测试：`osu-replay-judge` **58/58 passed**；`osu-parse` **115/115 passed**。
- 原版对照：167 组回放（283,863 个事件）逐事件零差异，详见 [TESTING.md](TESTING.md) 与 [COMPARISON.md](COMPARISON.md)。

## 许可

[MIT](LICENSE)
