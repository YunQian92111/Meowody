// SPDX-License-Identifier: GPL-3.0-only
//! host 尺寸推导（AC-8.1 / AC-8.2 / AC-8.3 / AC-8.4）。
//!
//! host 的长边是**默认 480 Epx**（不随歌词收缩，AC-8.2 的精神保留），但任务栏
//! 上的图标会占掉一段空间，此时按**固定档位表**降档（AC-8.4），不连续收缩。
//!
//! # 为什么是固定档位而不是连续收缩
//!
//! 用户 m03339 明确裁决「按固定档位缩」。连续收缩有三个实际问题：
//! 1. 每次图标增删都会让 host 变一个像素级的长度，视觉上像在**蠕动**；
//! 2. 歌词区长度连续变化 ⇒ 每档都有一屏字数，用户永远记不住「现在能看几个字」；
//! 3. 相邻两档之间没有视觉差异，用户分不清「是缩了还是刚才就那样」。
//!
//! 档位表让状态离散、可预期、可日志、可测试。
//!
//! 这个模块只做纯算术，不碰任何 Win32；调用方（`meowody-win` 的探测层）负责
//! 把「图标占用区间」与 DPI 传进来。

use crate::units::{HOST_LEN_EPX, SHORT_EDGE_EPX, SPACING_EPX, SPECTRUM_LEN_EPX, px_from_epx};

/// 避让档位表，单位 Epx，**从大到小**。
///
/// # 档位是怎么算出来的（96 dpi 实测，不是拍的）
///
/// 任务栏 1440 Px、图标组居中且组高 `g = 44n + 1`、上沿 `= (1440 − g) / 2`，
/// 每多 1 个图标上沿 −22。host 贴远端（远离图标组），所以「余量」= 图标组上沿
/// 减去 host 占掉的长度：
///
/// | 图标数 | 组上沿 y | 480 时余量 | 结论 |
/// |---|---|---|---|
/// | 7 | 566 | 86 | 不缩 |
/// | 10 | 500 | 20 | 不缩 |
/// | **11** | **478** | **−2** | **撞 ⇒ 降 432（余量 46）** |
/// | 13 | 434 | −46（对 432） | ⇒ 360 |
/// | 16 | 368 | −8（对 360） | ⇒ 288 |
/// | 19 | 302 | −14（对 288） | ⇒ 244 |
/// | 22 | 236 | −8（对 244） | ⇒ 146 |
///
/// # 下限 146 是硬边界
///
/// `48（封面）+ 2（间距）+ 96（频谱）= 146`，一格不多。再短就只能压频谱，
/// 与「频谱固定 96」直接矛盾。**不要往表里加比 146 更小的档**（比如 100）——
/// 那会让频谱被夹到 50 Px。
pub const AVOIDANCE_LEVELS_EPX: &[i32] = &[480, 432, 360, 288, 244, 146];

/// 默认档（= 最大档）。与 `HOST_LEN_EPX` 必须一致。
pub const AVOIDANCE_DEFAULT_EPX: i32 = HOST_LEN_EPX;

/// 歌词可见时，封面 + 频谱吃掉的固定长度（不含「频谱-歌词」那个间距）。
///
/// `48 + 2 + 96 = 146`。取名 `LYRICS_SLOT_PREFIX_EPX` 而不是「封面+频谱」，
/// 是因为它真正的用途是「从 host 长度里减掉它，剩下的就是歌词区」。
const PREFIX_EPX: i32 = SHORT_EDGE_EPX + SPACING_EPX + SPECTRUM_LEN_EPX;

/// 歌词区长度（Epx）：`host_len_epx − 146`。
///
/// # B1'：移除「频谱-歌词」间距（2026-12-12 用户裁决）
///
/// 原布局在频谱与歌词之间留 2 Epx 间距，歌词区长度为 `host − 148`。
/// B1' 去掉这个间距，歌词区紧贴频谱末端，长度变为 `host − 146`。
/// 频谱本身（96 Epx）与 AC-4.4 不受影响。
pub const fn lyrics_slot_len_epx(host_len_epx: i32) -> i32 {
    let v = host_len_epx - PREFIX_EPX;
    if v > 0 { v } else { 0 }
}

/// **歌词不画时** host 该有多长（Epx）：`封面 48 + 间距 2 + 频谱 96 = 146`。
///
/// # 为什么需要它（抖音 / B站 适配）
///
/// 抖音 / B站是视频类：**没有歌词、没有进度条**，只要「暂停 + 频谱」
/// （用户 2026-12-10 裁决）。host 照常内嵌、歌词区隐藏、**host 缩短**、频谱照常。
///
/// 「缩短」不该是「把歌词区留空」—— 那会在频谱后面留一大块空白，
/// 像是歌词没加载出来。所以直接让 host 只剩 `封面 + 频谱`。
///
/// # 为什么正好等于档位表最小档
///
/// `AVOIDANCE_LEVELS_EPX` 的下限 146 是硬边界（`48 + 2 + 96`），
/// 与本常量**同一个值**。所以「歌词隐藏」不需要新算法：
/// host 取 `min(档位避让结果, 146)` 即可，两者共用同一条下限。
///
/// **它不是降级**：视频类应用本来就只要这么长，所以 `degraded` 不因此置位。
pub const NO_LYRICS_HOST_LEN_EPX: i32 = SHORT_EDGE_EPX + SPACING_EPX + SPECTRUM_LEN_EPX;

/// 歌词区在 Px 下的长度。
pub fn lyrics_slot_len_px(host_len_px: i32, dpi: u32) -> i32 {
    let used = px_from_epx(PREFIX_EPX, dpi);
    let v = host_len_px - used;
    if v > 0 { v } else { 0 }
}

/// 理想 host 长边（Px）：默认档 480 Epx 按当前 DPI 折算。
///
/// AC-8.1（v0.4 口径）：96 / 120 / 144 / 192 dpi 下分别得到 480 / 600 / 720 / 960 Px，
/// 折回 Epx 恒为 480 ±2。
pub const fn ideal_host_len_px(dpi: u32) -> i32 {
    px_from_epx(HOST_LEN_EPX, dpi)
}

/// 「可用长度」→ 档位：返回不超过可用长度的**最大**档位（Epx）。
///
/// 可用长度比最小档还小时返回最小档 —— 注意这**不代表放得下**，
/// 只是「再降也没有意义了」，实际压缩由 `host_len_px` 处理并置降级。
pub fn level_fitting(available_epx: i32) -> i32 {
    for level in AVOIDANCE_LEVELS_EPX {
        if *level <= available_epx {
            return *level;
        }
    }
    *AVOIDANCE_LEVELS_EPX.last().expect("档位表不能为空")
}

/// 计算 host 长边：取「档位」与「物理可用长度」的较小者。
///
/// 返回 `(host_len_px, degraded)`：
/// - `degraded == true` 表示**档位本身**已经降到默认档以下，或被夹到可用长度；
///   调用方必须写降级日志（AC-8.3 / AC-8.4）。
/// - 可用长度 ≤ 0 时返回 `(0, true)`，调用方据此**不放置窗口**（绝不出现负宽度）。
///
/// # 为什么不设下限
///
/// 压缩后的 host 可能小于 48 Epx（短边），布局层会自行降级
/// （`LayoutReport.degraded`），但窗口本身仍然不会超出任务栏矩形（AC-8.3）。
pub fn host_len_px(available_px: i32, dpi: u32) -> (i32, bool) {
    if available_px <= 0 {
        return (0, true);
    }
    let dpi = crate::units::dpi_or_base(dpi);
    // 「可用」先折回 Epx 再查档，这样档位判断与 DPI 无关（档位表是 Epx 语义）。
    let available_epx = crate::units::epx_from_px(available_px, dpi);
    let level_epx = level_fitting(available_epx);
    let level_px = px_from_epx(level_epx, dpi);
    let len = level_px.min(available_px);
    let degraded = level_epx < AVOIDANCE_DEFAULT_EPX || len < level_px;
    (len, degraded)
}

/// 档位升降的死区（Epx）。
///
/// 照 AF 的 `Intersect` 双语义：**收缩立刻执行、扩张要两个跨 ≥200 ms 的样本都同意**。
/// 这里的两个数只表达「余量在什么区间内不动作」，时间维度由调用方（探测层）负责。
///
/// - 余量 **> 24 Epx** 才升档
/// - 余量 **< 8 Epx** 才降档
/// - `[8, 24]` 之间是死区，保持档位不动
///
/// # 为什么两个阈值不一样
///
/// 降档阈值小、升档阈值大，构成一个**滞回带**。如果两者相等（或都是 0），
/// 图标数量在边界上轻微抖动（比如拖一个图标进来又拖出去）会让 host 反复跳档，
/// 这是最刺眼的一种动：档位变化是整段长度突变，不是像素级微调。
pub const AVOIDANCE_UP_MARGIN_EPX: i32 = 24;
/// 见 [`AVOIDANCE_UP_MARGIN_EPX`]。
pub const AVOIDANCE_DOWN_MARGIN_EPX: i32 = 8;

/// 下一步该往哪个档走（`-1` 降、`0` 不动、`+1` 升）。
///
/// `current_epx` 是当前档位，`free_epx` 是「host 若保持当前档位还剩多少余量」。
/// 返回的目标档位（Epx）与方向。
///
/// # 为什么单独成一个纯函数
///
/// 升降逻辑是「滞回带 + 档位表边界」两件事的交叉，最容易写错也最容易在真机上
/// 表现为「档位卡住不升」或「来回跳」。抽成纯函数之后可以穷举所有
/// (当前档, 余量) 组合来钉死，不必等真机。
pub fn next_level_epx(current_epx: i32, free_epx: i32) -> i32 {
    let idx = match AVOIDANCE_LEVELS_EPX.iter().position(|l| *l == current_epx) {
        Some(i) => i,
        // 当前档不在表里（配置被手改过 / 表被改过）：回到默认档，不猜。
        None => return AVOIDANCE_DEFAULT_EPX,
    };
    if free_epx < AVOIDANCE_DOWN_MARGIN_EPX {
        // 余量不足：降到下一档（表是从大到小，所以 idx+1 是更短）
        return AVOIDANCE_LEVELS_EPX
            .get(idx + 1)
            .copied()
            .unwrap_or(AVOIDANCE_LEVELS_EPX[idx]);
    }
    if free_epx > AVOIDANCE_UP_MARGIN_EPX {
        // 余量充足：可以升一档。`idx` 为 0 已经是最大档，保持。
        return AVOIDANCE_LEVELS_EPX[idx.saturating_sub(1)];
    }
    AVOIDANCE_LEVELS_EPX[idx]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::units::epx_from_px;

    /// AC-8.1：96 / 120 / 144 / 192 dpi 下物理长度分别是 480 / 600 / 720 / 960 Px，
    /// 折回 Epx 恒为 480 ±2。
    #[test]
    fn ac_8_1_host_len_is_480_epx_at_all_required_dpis() {
        let want = [(96u32, 480i32), (120, 600), (144, 720), (192, 960)];
        for (dpi, want_px) in want {
            let (len, degraded) = host_len_px(i32::MAX / 2, dpi);
            assert_eq!(len, want_px, "dpi={dpi}");
            assert!(!degraded, "dpi={dpi} 不应降级");
            let epx = epx_from_px(len, dpi);
            assert!((epx - 480).abs() <= 2, "dpi={dpi} epx={epx}");
        }
    }

    /// 其它常见 DPI 也必须落在 ±2 Epx 内（100% / 125% / 150% / 175% / 200% / 225%）。
    #[test]
    fn ac_8_1_common_scales_stay_within_2_epx() {
        for dpi in [96u32, 120, 144, 168, 192, 216, 240, 288] {
            let (len, _) = host_len_px(i32::MAX / 2, dpi);
            let epx = epx_from_px(len, dpi);
            assert!((epx - 480).abs() <= 2, "dpi={dpi} len={len} epx={epx}");
        }
    }

    /// AC-8.2（v0.4 口径）：host 长度只受**图标占用**影响，与歌词内容无关。
    ///
    /// 由「函数签名里根本没有歌词参数」在编译期保证，这里再钉一次「同输入同输出」。
    #[test]
    fn ac_8_2_host_len_is_independent_of_lyrics() {
        for dpi in [96u32, 144, 192] {
            let a = host_len_px(2000, dpi);
            let b = host_len_px(2000, dpi);
            assert_eq!(a, b);
        }
    }

    /// AC-8.3：间隙不足时按可用间隙压缩，并置降级标志。
    #[test]
    fn ac_8_3_insufficient_gap_degrades_and_never_overflows() {
        // 144 dpi 下理想 720 Px；只有 400 Px 可用 ⇒ 可用折回 267 Epx ⇒ 档位 244。
        let (len, degraded) = host_len_px(400, 144);
        assert!(degraded);
        assert!(len <= 400, "绝不能超出可用间隙：len={len}");
        let epx = epx_from_px(len, 144);
        assert_eq!(epx, 244, "应落到 244 档（≤267 Epx 的最大档）");
    }

    /// 恰好等于理想长度不算降级。
    #[test]
    fn exactly_ideal_is_not_degraded() {
        let ideal = ideal_host_len_px(144);
        let (len, degraded) = host_len_px(ideal, 144);
        assert_eq!(len, ideal);
        assert!(!degraded);
    }

    /// 非正可用长度 → 0 且降级，调用方必须不放置窗口。
    #[test]
    fn non_positive_available_yields_zero() {
        for bad in [0i32, -1, -1000] {
            assert_eq!(host_len_px(bad, 144), (0, true), "available={bad}");
        }
    }

    /// 理想长度必须与 `px_from_epx(480, dpi)` 逐字一致（不许另写换算）。
    #[test]
    fn ideal_matches_units_conversion() {
        for dpi in [96u32, 120, 144, 192, 100, 125, 175, 225] {
            assert_eq!(ideal_host_len_px(dpi), px_from_epx(HOST_LEN_EPX, dpi));
        }
    }

    /// 档位表必须严格递减、以默认档开头、以 146 收尾。
    ///
    /// 146 = 封面 48 + 间距 2 + 频谱 96，是「歌词隐藏时也放得下三段」的硬下限。
    #[test]
    fn level_table_is_well_formed() {
        assert_eq!(AVOIDANCE_LEVELS_EPX.first().copied(), Some(AVOIDANCE_DEFAULT_EPX));
        assert_eq!(AVOIDANCE_LEVELS_EPX.last().copied(), Some(146));
        for w in AVOIDANCE_LEVELS_EPX.windows(2) {
            assert!(w[0] > w[1], "档位表必须严格递减：{} 后接 {}", w[0], w[1]);
        }
        // 每一档都必须能放下「封面 + 间距 + 频谱」三段（歌词可能隐藏）。
        let min_needed = SHORT_EDGE_EPX + SPACING_EPX + SPECTRUM_LEN_EPX;
        assert_eq!(min_needed, 146, "最紧的三段总长必须是 146");
        for level in AVOIDANCE_LEVELS_EPX {
            assert!(*level >= min_needed, "档位 {level} 放不下三段（需 {min_needed}）");
        }
    }

    /// 歌词区长度：480 档给 334，146 档给 0（≤96 判定由上层做，这里只算几何）。
    ///
    /// B1'（2026-12-12）移除了「频谱-歌词」间距，所以每档都比旧值多 2 Epx。
    #[test]
    fn lyrics_slot_takes_what_is_left() {
        assert_eq!(lyrics_slot_len_epx(480), 334, "480 − 146 = 334");
        assert_eq!(lyrics_slot_len_epx(432), 286);
        assert_eq!(lyrics_slot_len_epx(360), 214);
        assert_eq!(lyrics_slot_len_epx(288), 142);
        assert_eq!(lyrics_slot_len_epx(244), 98, "244 − 146 = 98");
        assert_eq!(lyrics_slot_len_epx(146), 0);
        // 比 146 还短：夹到 0，绝不返回负数（负宽度会让 `Rect` 变成空矩形，
        // 上层 `clamp_within` 之后表现为「歌词莫名消失」）。
        assert_eq!(lyrics_slot_len_epx(100), 0);
    }

    /// `lyrics_slot_len_px` 必须与 Epx 版在各 DPI 下自洽（±2 Px 舍入）。
    #[test]
    fn lyrics_slot_px_matches_epx_version() {
        for dpi in [96u32, 120, 144, 192] {
            for host_epx in AVOIDANCE_LEVELS_EPX {
                let host_px = px_from_epx(*host_epx, dpi);
                let got = lyrics_slot_len_px(host_px, dpi);
                let want = px_from_epx(lyrics_slot_len_epx(*host_epx), dpi);
                assert!(
                    (got - want).abs() <= 2,
                    "dpi={dpi} host={host_epx}Epx: px 版 {got} vs Epx 版折算 {want}"
                );
            }
        }
    }

    /// 档位查表：不超过可用长度的最大档。
    #[test]
    fn level_fitting_picks_largest_fitting() {
        assert_eq!(level_fitting(480), 480);
        assert_eq!(level_fitting(479), 432);
        assert_eq!(level_fitting(432), 432);
        assert_eq!(level_fitting(400), 360);
        assert_eq!(level_fitting(244), 244);
        assert_eq!(level_fitting(243), 146);
        // 比最小档还小：返回最小档（放不下是调用方的事，这里不返回 0）。
        assert_eq!(level_fitting(100), 146);
        assert_eq!(level_fitting(0), 146);
    }

    /// AC-8.4：余量 > 24 才升档、< 8 才降档，中间是死区。
    #[test]
    fn ac_8_4_hysteresis_band() {
        // 死区内不动
        for free in [8, 10, 16, 24] {
            assert_eq!(next_level_epx(360, free), 360, "余量 {free} 应保持 360 档");
        }
        // 余量 7 < 8 ⇒ 降档
        assert_eq!(next_level_epx(360, 7), 288);
        assert_eq!(next_level_epx(360, 0), 288);
        assert_eq!(next_level_epx(360, -50), 288);
        // 余量 25 > 24 ⇒ 升档
        assert_eq!(next_level_epx(360, 25), 432);
        assert_eq!(next_level_epx(360, 200), 432);
    }

    /// 升档不能超过表头，降档不能低于表尾。
    #[test]
    fn level_clamps_at_table_ends() {
        assert_eq!(next_level_epx(480, 1000), 480, "已经是最大档，升不上去");
        assert_eq!(next_level_epx(146, 0), 146, "已经是最小档，降不下去");
        assert_eq!(next_level_epx(146, -100), 146);
    }

    /// 一次只走一档（不是一步到位），这样连续增删图标时长度变化是阶梯而非跳变。
    #[test]
    fn level_moves_one_step_at_a_time() {
        assert_eq!(next_level_epx(480, 0), 432);
        assert_eq!(next_level_epx(432, 0), 360);
        assert_eq!(next_level_epx(360, 0), 288);
        assert_eq!(next_level_epx(288, 0), 244);
        assert_eq!(next_level_epx(244, 0), 146);
    }

    /// 不在表里的档位回落到默认档（配置被手改、表被改过时的兜底）。
    #[test]
    fn unknown_level_falls_back_to_default() {
        assert_eq!(next_level_epx(999, 100), AVOIDANCE_DEFAULT_EPX);
        assert_eq!(next_level_epx(0, 100), AVOIDANCE_DEFAULT_EPX);
        assert_eq!(next_level_epx(-5, 0), AVOIDANCE_DEFAULT_EPX);
    }

    /// 第 11 个图标（96 dpi 实测上沿 478）必须触发降档。
    ///
    /// 这条是本轮避让设计的**实测锚点**：480 撑到 10 个图标（余量 20），
    /// 第 11 个余量 −2 ⇒ 必须降。把阈值改坏这条会红。
    #[test]
    fn eleventh_icon_triggers_downgrade() {
        // host 贴远端、480 长 ⇒ 可用长度就是图标组上沿。
        let (len_10, degraded_10) = host_len_px(500, 96);
        assert_eq!(len_10, 480, "10 个图标（上沿 500）应保持 480");
        assert!(!degraded_10);

        let (len_11, degraded_11) = host_len_px(478, 96);
        assert_eq!(len_11, 432, "11 个图标（上沿 478）必须降到 432");
        assert!(degraded_11, "降档必须置 degraded");
    }

    // ---------- 歌词隐藏时的 host 长度（抖音 / B站 适配） ----------

    /// `NO_LYRICS_HOST_LEN_EPX` 必须**正好等于档位表最小档**。
    ///
    /// 两者都来自同一个下限 `封面 48 + 间距 2 + 频谱 96`。若哪天档位表加了
    /// 比 146 更小的档（注释里明确禁止），或本常量算错，这条会红。
    #[test]
    fn no_lyrics_host_len_equals_the_smallest_avoidance_level() {
        let smallest = *AVOIDANCE_LEVELS_EPX.last().expect("档位表不能为空");
        assert_eq!(
            NO_LYRICS_HOST_LEN_EPX, smallest,
            "歌词隐藏时的 host 长度必须与档位表下限一致（同一个 48+2+96）"
        );
    }

    /// 歌词隐藏时 host 最短也放得下封面 + 频谱，**不压频谱**。
    ///
    /// 这是「频谱固定 96」在视频类应用上的延伸：抖音/B站要频谱，
    /// 所以哪怕图标挤到最小档，频谱也必须保住 96 Epx。
    #[test]
    fn no_lyrics_host_len_still_fits_cover_and_full_spectrum() {
        let need = SHORT_EDGE_EPX + SPACING_EPX + SPECTRUM_LEN_EPX;
        assert_eq!(
            NO_LYRICS_HOST_LEN_EPX, need,
            "146 = 封面 48 + 间距 2 + 频谱 96，一格不多"
        );
    }

    /// 歌词隐藏时的长度换算成 Px，四档 DPI 下都放得下。
    #[test]
    fn no_lyrics_host_len_in_px_at_all_dpis() {
        for (dpi, want_px) in [(96u32, 146i32), (120, 183), (144, 219), (192, 292)] {
            assert_eq!(px_from_epx(NO_LYRICS_HOST_LEN_EPX, dpi), want_px, "dpi={dpi}");
        }
    }
}
