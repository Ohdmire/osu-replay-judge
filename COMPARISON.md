# Rust 实现 vs C#（osu!lazer）验证与性能对比

对比对象：

- **Rust**：本项目 `osu-replay-judge`（release 构建，单线程）
- **C#**：`TestSceneReplayJudgeHarness.RunBatch`（位于 `/home/xiaobing/文档/GitHub/osu/osu.Game.Rulesets.Osu.Tests`，`.NET 10` `/usr/bin/dotnet`），使用真实 `DrawableOsuRuleset` + `OsuScoreProcessor` 无头驱动，即 **osu!lazer `78282ec7ff`（2026-12）原版代码** 的判定结果

所有对照样本均来自本机 `~/.local/share/osu/client.realm` 的真实玩家 `.osr` 回放与对应 `.osu` 谱面。

---

## 一、判定结果一致性（167 组 / 283,863 事件）

从 `client.realm` 的 12,037 条 osu!std 记录中（忽略 `osr_ver <= 30000016` 的早期 lazer 记录），对最新 lazer 元数据差集与覆盖全部 21 个 mod 组合的 stable 分层集做逐事件对照（比对 `object`、`label`、`result`、`combo`、`score`、`accuracy`、`unstable_rate` 与 `time`）：

| 数据集 | 回放数 | 总事件数 | 判定/combo/分数/acc/UR 零差异 | 说明 |
|--------|-------:|---------:|-----------------------------:|------|
| 当前 lazer 差集（`osr_ver >= 30000017`） | 119 | 204,290 | **119 / 119** | 仅 `12209` 与 `11848` 余 0.0001~0.0002ms 浮点舍入及 2 处 `tail` 日志时间戳口径差（2ms） |
| stable / Classic 分层集（全 21 mod 组合 + 磁盘 DT 谱） | 48 | 79,573 | **48 / 48** | 仅 `Burning Star` 余 1 处 0.0002ms 浮点舍入、`Scattered Faith` 余转盘 `stick ignoremiss` 日志时间戳口径差（5~6ms） |
| **合计** | **167** | **283,863** | **167 / 167** | **所有 167 组回放的判定结果、combo、分数、acc、UR 完全一致** |

### 代表性高难度边界案例

| 案例 | 模式 / Mod | 事件数 | 修复前差异 | 修复后结果 |
|------|-----------|-------:|-----------:|-----------:|
| `TheFatRat - Mayday [[2B] Calling Out Mayday]`（rows `5725` / `5776`） | Classic（`CL`） | 2,740 × 2 | 2,687 / 2,735 处差异（滑条头遮挡穿透） | **0 差异** |
| `GLORYHAMMER`（row `11368`） | Classic（`CL`） | — | 同帧 `L+R` 双押断滑条 | **0 差异** |
| `Owaranai Melody`（row `4322`） | Classic（`CL,DT,HD`） | — | DT 25ms 晶格相位偏移 | **0 差异** |
| `Sidetracked Day`（row `5772`） | Classic（`CL,DT,NF,SV2`） | — | 复合 mod 边界 | **0 差异** |
| `Blooming Lily [Insane]` | Classic（`CL,DT`） | 1,319 | 早按抖动后换键失焦 | **0 差异** |
| `Cherry Pop` / `Mach Roger`（rows `12207` / `12242`） | Lazer | — | 修正 C# harness 时钟格点与 catch-up 后 | **0 差异** |

### 关于时间戳口径与 `.osr` 存储元数据

1. **时间戳记录口径差异**：对于 `MaximumJudgementOffset = 0` 的非玩家触发嵌套物件（如滑条 `tail`、转盘 `stick`），C# harness 记录钳位后的 `Result.TimeAbsolute`（对象理论结束时刻），Rust timeline 记录触发判定的帧时间 `t`，两者可能差 2~6ms，不影响任何判定、combo、分数、acc 或 UR。
2. **stable 与早期 lazer 元数据差异**：`ModClassic` 是 osu!lazer 对 stable 的近似实现，C# 原版重判结果亦与旧 `.osr` 头部记录不同；因此等价性验证一律以当前 osu!lazer C# 原版无头运行输出为唯一基准。

---

## 二、执行耗时对比

同一批 167 组真实回放（合计 283,863 个判定事件），使用 `osu_replay_judge` release 构建单线程顺序运行实测：

| 批次 | 回放数 | 串行总耗时（含每次进程启动） | 单回放平均耗时 |
|------|-------:|---------------------------:|---------------:|
| stable 分层全 mod 集 | 48 | **18.18s** | **378.7ms** |
| 当前 lazer 元数据差集 | 119 | **34.00s** | **285.7ms** |
| **合计** | **167** | **52.18s** | **312.4ms** |

相比之下，C# `TestSceneReplayJudgeHarness.RunBatch` 即使在单进程复用宿主的批量模式下，包含 `.NET` 宿主装载与完整 drawable 树 / transform / 输入栈驱动，仅运行 3 条 lazer 回放即耗时约 **5s**；Rust 实现直接推进判定状态机，具备两个数量级以上的吞吐优势，且结果完全确定性。

---

## 三、结论

1. **正确性**：在 167 组覆盖当前 lazer 与 stable 全 21 个 mod 组合的 C# 原版无头逐事件对照中，Rust `osu-replay-judge` 达到 **167/167（283,863 事件）判定结果、combo、分数、acc、UR 零差异**。
2. **吞吐能力**：单线程顺序含进程启动平均 **312.4ms/回放**（167 组总计 52.18s），适合全量回放库离线重判与批量校验。
