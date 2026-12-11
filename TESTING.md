# 测试与验证记录

本文档记录 `osu-replay-judge`（及解析底座 `osu-parse`）针对官方 `osu!lazer`（commit `78282ec7ff`，2026-12）源码审计与最新 167 组 C# 原版逐事件校验的方法、数据集、结果、已修复语义差异与已知限制。

---

## 一、验证方法

### 1. 单元测试

- `osu-replay-judge`：`cargo test`（15 个测试），覆盖判定窗口、同帧双键 tracking、经典滑条头生命周期、DT 25ms 参考网格对齐、非 classic 超时强 miss 顺序、血量/drain rate 边界及 RX/AP/AT/SO。
- `osu-parse`：`cargo test`（77 个测试），覆盖 `.osu`/`.osb`/`.osr` 解码、时间线与缓动求值、控制点排序继承以及新旧两版堆叠等后处理逻辑。

### 2. 本地 `client.realm` 批量筛查

使用 [realm-db-reader](https://github.com/Ohdmire/realm-db-reader) 从本机 `~/.local/share/osu/client.realm` 提取全部 **12,037** 条有效 osu!standard 分数（含谱面与回放文件），先批量运行 `osu_replay_judge` 与库内/回放头元数据对照，筛选出元数据不吻合的回放进入 C# 原版逐事件验证（早期 lazer 版本 `<= 30000016` 规则已迭代变更，按需求忽略）。

### 3. C# 原版逐事件对照（正确性基准）

通过 `TestSceneReplayJudgeHarness.RunBatch`（`.NET 10`，`/usr/bin/dotnet`）无头驱动真实 `DrawableOsuRuleset` + `OsuScoreProcessor` 跑完同一回放，再与 Rust `--timeline` 输出逐事件比对 **时间 / 物件 / 标签 / 判定结果 / combo / 分数 / acc / UR**。

```sh
cd /home/xiaobing/文档/GitHub/osu
OSU_JUDGE_BATCH=<manifest.json> HARNESS_SELF_CHECK=1 \
/usr/bin/dotnet test osu.Game.Rulesets.Osu.Tests/osu.Game.Rulesets.Osu.Tests.csproj -c Debug \
  --filter "FullyQualifiedName~TestSceneReplayJudgeHarness.RunBatch"

# Rust 侧：
./target/release/osu_replay_judge <map.osu> <replay.osr> --mode <classic|lazer> --timeline t.tsv
```

注：C# harness 已修正 `manualClock` 初始 60Hz 格点对齐，并在每帧加入有界 catch-up 循环，消除了 Debug 构建约 10ms 抽帧截断引起的 DT 非确定性偏差；`HARNESS_SELF_CHECK=1` 同时校验 C# 自身增量 UR、事件条数与 `ScoreProcessor` 终值一致性。

---

## 二、测试集与结果（2026-12，参照 `osu` `78282ec7ff`）

### `client.realm` 全量分桶（12,037 条 osu!std）

| 分类 | 总数 | 元数据全等 | 不支持 mod | 元数据差集 | 本轮 C# 对照策略 |
|------|-----:|-----------:|-----------:|-----------:|------------------|
| 当前 lazer（`osr_ver >= 30000017`） | 430 | 310 | 1（RX） | 119 | 全部 119 条跑 C# |
| stable / Classic（`osr_ver < 30000000`） | 4,183 | 720 | 7（SO） | 3,456 | 按全部 21 个 mod 组合分层抽 47 条 + 磁盘 `Blooming Lily DT` 共 48 条 |
| 早期 lazer（`30000000..=30000016`） | 7,424 | — | — | — | 按需求忽略（历史版本规则差异） |

### C# 原版逐事件对照结果（共 167 组 / 283,863 事件）

| 数据集 | 回放数 | 总事件数 | 判定/combo/分数/acc/UR 零差异 | 纯时间戳/浮点舍入说明 |
|--------|-------:|---------:|-----------------------------:|------------------------|
| 当前 lazer 差集（`>= 30000017`） | 119 | 204,290 | **119 / 119** | `12209` `''''''` 余 1 处滑条 `0.0002ms` 浮点舍入；`11848` `Goodbye Goodnight` 余 1 处 `0.0001ms` 浮点舍入与 2 处 `tail`（`MaximumJudgementOffset=0`）`Result.TimeAbsolute` vs 帧时间 `t`（2ms） |
| stable 分层全 mod 集（含 `Mayday [2B]`、`Blooming Lily DT`） | 48 | 79,573 | **48 / 48** | `Burning Star` 余 1 处滑条 `0.0002ms` 浮点舍入；`Scattered Faith` 余 20 处转盘 `stick ignoremiss`（`MaximumJudgementOffset=0`）`TimeAbsolute` vs 帧时间 `t`（5~6ms） |
| **合计** | **167** | **283,863** | **167 / 167** | **无任何判定结果、combo、分数、acc 或 UR 差异** |

注：stable 回放之所以会有大量条目与库内/`.osr` 头部元数据不一致，是因为 osu!lazer 的 `ModClassic` 本身是对 osu!stable 的近似实现，C# 原版重判结果亦与 `.osr` 头部不同；经本轮对照，Rust 版已在全 21 个 mod 组合的 48 条代表回放上与 C# `ModClassic` 达成完全一致（含此前分歧最大的 `Mayday [2B]` 两张图从 2,687 / 2,735 处差异降至 0 差异）。

### 单元测试结果

- `osu-replay-judge`：`cargo test` — **15 passed; 0 failed**
- `osu-parse`：`cargo test` — **77 passed; 0 failed**

---

## 三、本轮源码审计发现并修复的核心语义差异

| # | 差异点 | 触发案例 / 定位方式 | 影响与修复内容 |
|---|--------|---------------------|----------------|
| 1 | 同帧双键与 `HitAction` / `timeToAcceptAnyKeyAfter` | `GLORYHAMMER`、`Blooming Lily DT` | `tick` 改为先释放松开键再按 `Left`→`Right` 逐键推入并分发；`head_hit_action` 移至 `circle_hit_attempt_inner` 返回后记录；统一 `update_tracking` 与 `update_tracking_with` |
| 2 | Classic 滑条头输入生命周期遮挡 | `Mayday [2B]`（rows `5725` / `5776`） | `DrawableHitObject` 不因 `Alpha=0` 或 `IsPresent=false` 退出输入队列，改为按 `DrawableHitCircle.UpdateHitStateTransforms` + `Expire()` 的 `LifetimeEnd`（`Hit` `+801ms` / `Miss` `+101ms`）在 `slider_update` 标记过期 |
| 3 | 60Hz 参考时钟网格与速率对齐 | `Owaranai Melody`（DT+HD） | `Engine::run` 对齐 `frame_step = SIXTY_FRAME_TIME * rate`，消除 DT 下 25ms 晶格相位偏移 |
| 4 | 非 classic 模式超时 miss 强 miss 顺序 | 源码审计 + 单元测试 | `circle_update` 与 `try_judge_nested(Head)` 超时 miss 时补全 `start_time_ordered_handle_hit` |
| 5 | `HitWindows::window_for(Miss)` 与 classic 子开关拆分 | 源码审计 + 单元测试 | `window_for(HitResult::Miss)` 返回 `MISS_WINDOW`（`400.0`）；拆分 `classic_note_lock` / `classic_slider_behaviour` / `classic_health` |
| 6 | 血量求解死循环与非 classic 血量细节 | 源码审计 + 单元测试 | `compute_drain_rate` 步长改 `i32::wrapping_mul(2)` 避免死循环；修复 `build_health` 转盘 combo 边界、`slider` combo-end bonus、fail 阈值（`<= 1e-7`）及 `stick` 免疫 |
| 7 | 转盘旋转速率浮点精度 | 源码审计 | 按 `f64` 缩放转盘转速后再转 `f32` |
| 8 | `osu-parse` 控制点排序去重与 v<6 滑条堆叠 | 源码审计 + 单元测试 | 解析 `slider_velocity_multiplier` 前先对 `difficulty_points` 排序去重；`apply_stacking_old` 对滑条终点改为 `position + path.position_at(1.0)` |

---

## 四、已知限制

- PP 不实现（由下游如 `rosu-pp` 承担；HP 与失败状态已由 `health.rs` 实现）。
- Relax / Autopilot / Autoplay / Spun Out 已在后续提交（`fe76f50`）中补充支持，上述 167 组 C# 对照跑在常规 mod 集上。
- 日志时间戳中 `MaximumJudgementOffset = 0` 的非玩家触发嵌套判定（例如 `tail` 与转盘 `stick`）：C# harness 输出被钳位到对象理论结束时间的 `Result.TimeAbsolute`，Rust timeline 输出触发判定的帧时间 `t`，两者差 2~6ms，不影响任何判定结果、combo、分数、acc 或 UR。
