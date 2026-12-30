# osu-replay-judge

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-2024%20edition-orange.svg)](Cargo.toml)
[![Validation](https://img.shields.io/badge/harness%20validation-167%20cases%20%7C%20167%20result--exact-brightgreen.svg)](TESTING.md)

用 Rust 实现的 osu!standard 回放判定模拟器，Lazer 模式以 [osu!lazer](https://github.com/ppy/osu)（`78282ec7ff`，2026-12）为参照逐事件复刻判定语义，Classic / osu!stable 回放路径则参考了 [danser-go](https://github.com/Wieku/danser-go) 的 `processStable` / `processTicksStable` 实现。给定 `.osu` 谱面与 `.osr` 回放（或 `--auto` 生成），输出每一时刻的判定结果、combo、分数、准确率、UR 与 HP 血量。无任何 C# 运行时依赖，167 组真实回放单线程批跑均值约 **312ms/回放**。

## 用法

```sh
osu_replay_judge <beatmap.osu> [<replay.osr>] [--auto] [--mods <bits>] [--mode classic|lazer] [--timeline <out.tsv>] [--json]
```

- `--auto`：无需 `.osr`，按谱面生成 Autoplay 回放。
- `--mods <bits>`：覆盖回放/Autoplay 使用的 legacy mod 位标志。
- `--mode <classic|lazer>`：默认按回放版本自动选择（`version < 30000000` 走 `ModClassic`，否则走 lazer 默认规则）。
- `--timeline <out.tsv>`：输出逐事件 TSV（时间、物件、结果、combo、分数、acc、UR、时间偏移）。
- `--json`：以 JSON 输出摘要（同时含 `standardised` 原生分与 `classic` 换算显示分）。

## 安装

```sh
cargo install --git https://github.com/Ohdmire/osu-replay-judge
# 或本地编译
cargo build --release
```

## 支持范围

- **谱面**：osu! file format v4 ~ v14 与 lazer 格式（v128+）。
- **回放与 Mod**：stable（`.osr` legacy）与 lazer 原生（`version >= 30000000`），支持 `DT/NC/HT/HR/EZ/HD/FL/RX/AP/AT/SO/SD/PF/NF` 等。
- **不实现**：PP 计算（由下游如 `rosu-pp` 承担）。

## 核心特性

- **帧稳定更新模型（Lazer）**：完整复刻 `FrameStabilityContainer` + `FramedReplayInputHandler` 的 60fps 参考时钟与速率网格、每帧消费回放帧及光标线性插值。
- **Stable 回放判定路径（参考 [danser-go](https://github.com/Wieku/danser-go)）**：Classic 模式下仅在 `.osr` 真实关键帧上执行判定（不引入 60Hz 插值假帧），采用整数截断并钳制的滑条尾时间 `max(start + dur/2, end - 36)`、`processTicksStable` 单点判定、stable 双键交替与单活跃滑条规则，以及与 stable 一致的滑条尾/本体连击结算。
- **输入与音锁**：`LegacyHitPolicy`（stable 音锁、堆叠锁与 Classic 滑条头输入生命周期遮挡）与 `StartTimeOrderedHitPolicy`（乱序与超时强 miss），同时记录 `Engine::shakes` 抖动事件供渲染端使用。
- **物件与嵌套判定**：圆、滑条（`SliderInputManager` 2.4× follow 圈、头/tick/repeat/tail、classic 比例判定与 lazer 忽略判定）与转盘（`SpinnerSpinHistory` 转速累积、bonus tick）；以及 `RX` 自动点击、`AP` 自动寻路、`AT` 自动演奏、`SO` 自动转盘。
- **计分与血量**：`ScoreProcessor` 状态机（combo、acc、V2 mod 倍率、Welford 增量 UR）与双路径 `HealthProcessor`（lazer 扣血/combo 尾加成/break 豁免/二分求解 drain rate；classic 迭代 `testDrop` solver）。

## 模块结构

```text
src/
├── main.rs      CLI
├── engine.rs    判定引擎（帧稳定主循环、hit policy、tracking、spinner、RX/AP/SO）
├── auto.rs      Autoplay 回放生成器（OsuAutoGenerator 移植）
├── score.rs     ScoreProcessor（分数/combo/acc/UR）+ classic 显示分
└── health.rs    HealthProcessor（lazer / classic 双路径血量与 drain rate 求解）
```

谱面/回放解析、曲线数学与堆叠后处理已抽取至共享 crate [osu-parse](https://github.com/Ohdmire/osu-parse)，本 crate 直接 re-export 相关模块。

## 验证

- **单元测试**：`osu-replay-judge`（`cargo test`）**23/23 passed**；`osu-parse` **77/77 passed**。
- **C# 原版逐事件对照**：通过本地 lazer 仓库的 `TestSceneReplayJudgeHarness` 无头驱动真实 `DrawableOsuRuleset` + `OsuScoreProcessor`，对 `client.realm` 中筛选出的 **167 组回放（283,863 个事件）** 逐事件比对：**167/167 判定结果、combo、分数、acc、UR 零差异**。

详见 [TESTING.md](TESTING.md) 与 [COMPARISON.md](COMPARISON.md)。

## 许可

[MIT](LICENSE) © 2026 ATRI1024
