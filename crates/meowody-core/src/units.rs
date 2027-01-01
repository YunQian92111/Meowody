// SPDX-License-Identifier: GPL-3.0-only
//! Epx / Px 换算与全部尺寸常量。
//!
//! 需求 §3：**Epx 与 Px 是两个不同的东西**。Epx 是与 DPI 无关的逻辑尺寸，
//! Px 是物理像素。窗口矩形、`SetWindowPos`、裁剪区域一律用 Px。
//!
//! 需求 §3 同时规定：**全项目只有这一份换算**，任何模块自己写 `* dpi / 96` 都算缺陷。
//! 因此本模块之外的任何地方都不允许出现 `dpi` 参与乘除的尺寸计算。

/// DPI 基准，即 100% 缩放。
pub const BASE_DPI: u32 = 96;

/// 短边（host 厚度基准），单位 Epx（§5.2）。
pub const SHORT_EDGE_EPX: i32 = 48;

/// host 长边基准，单位 Epx（§5.2 / FR-8 / AC-8.1）。
///
/// # v0.4：360 → 480（用户 m03046「咱们直接先占上480」）
///
/// 控制区（三个按钮 + 直线进度条）整个删掉之后，主轴让出来 66 + 2 = 68 Epx；
/// 再加长到 480，多出来的空间全给歌词与频谱。
///
/// **480 是「96 dpi 撑得住 10 个任务栏图标」的实测上限**，不是随手取的整数：
/// 任务栏 1440 Px、图标组居中且组高 `g = 44n + 1`、上沿 `= (1440 − g)/2`，
/// 每多 1 个图标上沿 −22。实测 10 个图标时上沿 500、host 余量 20；
/// 第 11 个上沿 478 ⇒ 余量 −2，**开始撞**。所以默认档 480，撞了按
/// [`crate::sizing::avoidance_levels_epx`] 的档位表往下降。
pub const HOST_LEN_EPX: i32 = 480;

/// 封面边长，单位 Epx（§5.2：正方形，边长 = 短边）。
pub const COVER_EDGE_EPX: i32 = SHORT_EDGE_EPX;

/// 封面**显示**相对占地矩形的内缩量（Epx，用户 2026-12-15「封面占地不变，显示小一点」）。
///
/// 布局/命中/频谱/歌词一律按 `COVER_EDGE_EPX`（48）算 —— 占地不变；只有贴图与暂停
/// scrim 绘制时把矩形四边各内缩 2 Epx ⇒ 96 dpi 下显示 44×44、四周留 2px 空白。
/// 比例随 DPI：`px_from_epx(2, dpi)`。改成 0 即回到「显示=占地」。
pub const COVER_DISPLAY_INSET_EPX: i32 = 2;

/// 内容间距，单位 Epx（§5.2「2–4」）。取区间下界 2：
/// 48 Epx 的短边里要放封面 + 控制区 + 频谱 + 两行歌词，间距每多 1 Epx
/// 就从歌词区扣 3 Epx（三处间距），下界能留出最多歌词空间。
pub const SPACING_EPX: i32 = 2;

/// 歌词当前行字号，单位 Epx。
///
/// # v0.4：14 → 18（用户 m03299 / m03335「字号加到18 / 16」）
///
/// v0.3 是 14 / 12，真机上用户仍嫌小（m03295「咱们的歌词字还是有点小」）。
/// v0.4 直接加到 18 / 16，靠 host 从 360 加长到 480 腾出的空间抵消——
/// 一屏字数不减反增：12 字 → **18 字**。
///
/// 96 dpi 下 18 号的笔画最细处约 1 Px，**接近「会糊」的边界**。
/// 真机看不下就别硬撑，宁可回到 17/15（用户「丑零容忍」），
/// 但未经用户确认不许自己改。
///
/// # P1-3 字号微调（2026-12-13）：18 / 16 → 19 / 17（只 +1）
///
/// B3' 的目标：让单列占用更长、空洞更小，且不触发
/// 「挤」的风险。交叉轴带宽 [`LYRIC_CUR_CROSS_EPX`] 同步 +1，
/// [`LYRIC_CROSS_MARGIN_EPX`] 由 5 降到 4，维持
/// 当时的 `cur + gap + next = short − 2×margin` 恒等式（19+4+17 = 48−2×4 = 40）；
/// 其中 next 于 v1.11.1 再 −1 → 16（见下），当前行 19 不变。
/// 144 dpi 换算 19→29 / 16→24，block 59 < 短边 72，不溢出。
pub const LYRIC_CUR_EPX: i32 = 19;

/// 歌词下一行字号，单位 Epx。
///
/// # v0.4：12 → 16
///
/// 跟着当前行一起加大（初始 18 : 16，P1-3 后 19 : 17），保持「当前行更大」的层级。
/// **v1.11.1 用户反馈（2026-12-23）**：小字「再小一个字号」，差值由恒 2 → **恒 3**，
/// 默认 19/16；同时横排小字向上挪 1 Epx（`layout::LYRIC_ROW_NEXT_LIFT_EPX`）。
/// 主次仍由**颜色**（`text_primary` vs `text_secondary`）与字号共同区分。
pub const LYRIC_NEXT_EPX: i32 = 16;

/// 竖排歌词沿**主轴**（字往下排的方向）相邻两字之间的额外间距，单位 Epx。
///
/// # 用户 2026-12-15「不加大字号，但是字间距可以加点一点，挤在一起太丑了」
///
/// 当时字号保持不变（19/17；v1.11.1 起小字单独 −1 → 16，本轮不动主字距）——
/// 只在每格绘制之后、下一格开始之前多留 `gap` 像素的空白。96 dpi 下 2 px、
/// 144 dpi 下 3 px。它**只影响主轴排版**，所以测量端（`vertical_content_len`，
/// 驱动滚动锚点）与绘制端（`push_vertical_mixed_impl`）必须同时把它算进
/// 内容长度，否则又会出现「日志说该滚、屏幕没动」的锚点漂移。
///
/// 与交叉轴的 [`LYRIC_COLUMN_GAP_EPX`]（两列之间的缝）是两个正交维度，别混。
pub const LYRIC_MAIN_GAP_EPX: i32 = 2;

/// 歌词当前行在**交叉轴**上占的宽度，单位 Epx（= 当前行字号）。
///
/// # 从「分带宽」改成「带宽 = 字宽」（用户 m02312）
///
/// 用户说歌词「还是太靠边」「就不能直接居中吗」。根因不是留白不够，而是
/// **带宽比字宽**：96 dpi 下带宽 24 Px、字号只有 14 Px，文字又从带左端开始排，
/// 带子里右边空 10 Px，整块墨迹中心落在 x≈19，而任务栏中心是 24 —— 永远偏左。
/// 加多少边距都只是把「带」挪进去，墨迹仍贴带左端。
///
/// 所以带宽直接等于字号：字正好填满带子，墨迹边界就是带边界，居中才真居中。
/// （原注释举例基于 14 Px 的旧字号；P1-3 后当前行带宽 = 字号 = 19。）
pub const LYRIC_CUR_CROSS_EPX: i32 = 19;

/// 歌词下一行在**交叉轴**上占的宽度，单位 Epx（= 下一行字号 [`LYRIC_NEXT_EPX`]）。
pub const LYRIC_NEXT_CROSS_EPX: i32 = 16;

/// 两行歌词在交叉轴上**彼此之间**的间隙，单位 Epx。
///
/// # 为什么必须有这个值（用户 m02392 → m02458）
///
/// 带宽改成等于字宽之后，两行带子是**相邻**的（原 14 | 12，间隙 0），
/// 于是两列字的笔画直接贴在一起，看着像一整坨。用户 m02392
/// 「他妈的你给两句歌词挨那么近干啥 他俩是不是有点过于近了」⇒ 先取 4 Epx；
/// m02458「他俩之间的缝也可以加大一点 就一点」—— 这一步**没有**再改这个常量：
/// 缝变宽是 [`LYRIC_NEXT_SHIFT_EPX`] 把下一行往外挪出来的（4 → 实际 6），
/// 当前行因此一个像素都没动（用户 m02504「我感觉当前歌词的位置挺好的」）。
pub const LYRIC_COLUMN_GAP_EPX: i32 = 4;

/// 下一行歌词**单独**朝物理边界多加的位移，单位 Epx（正值 = 更靠近贴边那一侧）。
///
/// # 为什么不挪整块，只挪下一行（用户 m02499）
///
/// 用户原话「如果只是把下一句歌词往物理边界移一点点 不就能让左边没那么空
/// 然后中间缝还大一点点了吗」。这一句同时解决了两个诉求，而且**不用让步**：
///
/// - 下一行贴着物理边界那一侧，把它往边界挪 ⇒ 那一侧的空隙变小（「左边没那么空」）；
/// - 它与当前行之间的缝随之变大（「中间缝还大一点点」）；
/// - 当前行**不动**，视觉主体位置稳定 —— 挪整块会让当前行也跟着动，反而更晃。
///
/// 方向按**物理边界**取，不按坐标原点：同一句「往边界挪」在 Bottom 停靠是往下、
/// 在 Top 停靠是往上。按坐标统一加会让 Top/Bottom 差出 2×shift，
/// `top_is_vertical_mirror_of_bottom` 直接红（实测 y 30 vs 29）。
pub const LYRIC_NEXT_SHIFT_EPX: i32 = 2;

/// 歌词两行在**交叉轴**上距物理边界 / 内侧边缘的基准留白，单位 Epx。
///
/// # 由「居中」算出，不是手调的观感数
///
/// 两带 + 列间隙总宽 `19 + 4 + 16 = 39`，两侧各 `(48 - 39) / 2 = 4`（取整），
/// 整块（两带 + 列间隙）作为一个整体居中的基准；下一行再单独朝边界挪
/// [`LYRIC_NEXT_SHIFT_EPX`]。
///
/// # 这个常量**不参与任何像素计算**（别去「顺手修」）
///
/// `layout::build()` 里真正的边距是**由居中推导**的：
/// `baseline = (cross_len - (cur_w + gap + next_w)) / 2`。
/// 改这个常量一个像素都不会动，它只被 `spec_numbers_are_pinned` 的恒等式引用。
///
/// 千万不要改成 `let margin = px_from_epx(LYRIC_CROSS_MARGIN_EPX, dpi)` 再减：
/// 144 dpi 下 `19→29 / 16→24 / gap→6`，和是 59，若按旧 17→26 口径则是 61，
/// 再加 `2×px_from_epx(4,144) = 12` 已达 73 > 72，会直接溢出 cross_len；
/// 而实际 `build()` 的居中公式由余量推导，不依赖这个常量。
pub const LYRIC_CROSS_MARGIN_EPX: i32 = 4;

/// 歌词槽**主轴尾端**的 alpha 渐隐带宽，单位 Epx。
///
/// # 它在修什么（真机实测后才定的语义）
///
/// 原方案（§3 P0-B 的 B2'）写的动机是
/// 「槽 332 只用 189、底部空 143 px，加渐隐把『没填满』变成『留白』」。
/// **实测否定这个动机**：量了 2096 张正常真机帧（`b2_measure_bottom.py`），
/// 歌词墨迹底端 p50 = raw y339、p90 = y339，落到槽底最后 24 px（y456..480）
/// 的帧是 **0 / 2096**。那块区域从来没有墨迹 —— 给透明像素做 alpha 渐隐
/// 等于什么都没做，是个安慰剂。
///
/// 真正的硬缺陷在**超长行滚动**时：`clip_to_slot` 把字形沿槽底直接截断，
/// 半个字的笔画像被刀切掉（滚动帧实测 19/275 = 6.9% 会踩到）。
/// 渐隐让这个截断变成柔和溶出 —— 这才是 apple-design §12
/// 「scroll edge effect，不要硬分割线」的原意。
///
/// # 为什么是 24
///
/// 当前行一格 = 19 Epx，24 Epx ≈ 1.26 格 ⇒ 尾端最多影响约 2 个格子，
/// 形成 2 级渐变。**不去追 3–4 级**：格内 alpha 是整格统一的（字形 alpha
/// 走 `TextArea.default_color`，不能逐像素改），再宽的带只会让更多字变淡，
/// 却拿不到更细的过渡。
///
/// # 只作用于尾端，不作用于顶端
///
/// 顶端 `slot.y` 是**内容起点**：每一行歌词的第一个字都贴在那里。
/// 在顶端做渐隐会让每行的首字永远半透明 —— 那不是动效，是坏掉。
/// 尾端才可能是「内容被截断的地方」。
pub const LYRIC_EDGE_FADE_EPX: i32 = 24;

/// 频谱沿主轴的长度，单位 Epx（用户 m03093 裁决「频谱96」）。
///
/// # 为什么改成固定值而不是比例
///
/// v0.3 用的是 `SPECTRUM_RATIO_DEFAULT = 0.19`（比例制），为此还带着
/// `SPECTRUM_RATIO_MIN` / `SPECTRUM_RATIO_MAX` 一对夹取窗口，并在
/// `LayoutInput` 里塞了个 `spectrum_ratio` 字段 —— 三轮真机口述
/// （0.267 → 0.16 → 0.18 → 0.19）都是在这条比例链上调。
///
/// v0.4 用户直接给了绝对值「频谱96」，比例制就此作废。
/// **三个常量与 `LayoutInput.spectrum_ratio` 字段全部删除**，
/// 换成这一个常量：四向、四档 DPI、与歌词有无**都恒为 96 Epx**。
///
/// 代价如实记录：避让到最小档 146 时频谱占 host **66%**（146 − 48 − 2 = 96），
/// 视觉上是「一段频谱 + 一块圆盘」。这是「固定 96」的必然结果，用户已知情
/// **不要为了「不浪费」让它跟着缩。**
pub const SPECTRUM_LEN_EPX: i32 = 96;

/// 四舍五入的整数版 `MulDiv`。`dpi == 96` 时恒等。
///
/// 需求 §3 给定的实现，逐字照抄，不得改写：
/// `px_from_epx(48, 144) == 72`、`px_from_epx(360, 144) == 540`。
pub const fn px_from_epx(epx: i32, dpi: u32) -> i32 {
    ((epx as i64 * dpi as i64 + 48) / 96) as i32
}

/// Px 折回 Epx。`dpi == 96` 时恒等。
///
/// 需求 §3 给定的实现，逐字照抄。
///
/// 注意：`dpi` 必须 ≥ 1。边界上取 DPI 的地方请先过 [`dpi_or_base`]，
/// 否则这里会因除零 panic。
pub const fn epx_from_px(px: i32, dpi: u32) -> i32 {
    ((px as i64 * 96 + dpi as i64 / 2) / dpi as i64) as i32
}

/// DPI 兜底：0 视作 96。
///
/// 需求 §8.4 的 DPI 回退链最后一档是「≤0 用 96」。换算函数本身不兜底
/// （那会把错误 DPI 悄悄洗成正确值），要求调用方在边界处显式过一遍本函数。
pub const fn dpi_or_base(dpi: u32) -> u32 {
    if dpi == 0 { BASE_DPI } else { dpi }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 需求 §13 的实测表：Epx→Px 在 96/120/144/192 dpi 下的全部目标值。
    ///
    /// 表头顺序：48（短边）/ 96（频谱，v0.4 固定）/ 480（host 长边，v0.4）
    /// / 19（当前行字号，P1-3 后）。
    ///
    /// # 这四个数是按公式自己算的，不是从旧表推的
    ///
    /// `px_from_epx(v, dpi) = (v*dpi + 48) / 96`（整数除）。抄错一位就会在某个 DPI
    /// 上静默偏 1 Px，而布局的交叉轴分配会被这个 1 Px 放大成「两行带宽和 ≠ 短边」。
    /// 逐项验算（P1-3 字号 19 Epx 后，第 4 列是当前行字号）：
    /// 96→[48,96,480,19]、120→[60,120,600,24]（23.75 舍入成 24）、
    /// 144→[72,144,720,29]（28.5 舍入成 29）、192→[96,192,960,38]。
    #[test]
    fn epx_to_px_matches_spec_table() {
        let table: [(u32, [i32; 4]); 4] = [
            (96, [48, 96, 480, 19]),
            (120, [60, 120, 600, 24]),
            (144, [72, 144, 720, 29]),
            (192, [96, 192, 960, 38]),
        ];
        for (dpi, want) in table {
            assert_eq!(
                px_from_epx(SHORT_EDGE_EPX, dpi),
                want[0],
                "{SHORT_EDGE_EPX} Epx（短边）@ {dpi} dpi"
            );
            assert_eq!(
                px_from_epx(SPECTRUM_LEN_EPX, dpi),
                want[1],
                "{SPECTRUM_LEN_EPX} Epx（频谱）@ {dpi} dpi"
            );
            assert_eq!(
                px_from_epx(HOST_LEN_EPX, dpi),
                want[2],
                "{HOST_LEN_EPX} Epx（host 长边）@ {dpi} dpi"
            );
            assert_eq!(
                px_from_epx(LYRIC_CUR_EPX, dpi),
                want[3],
                "{LYRIC_CUR_EPX} Epx（当前行字号）@ {dpi} dpi"
            );
        }
    }

    /// 96 dpi 时两个方向都是恒等映射（§3「96dpi 时 1 Epx = 1 物理 px」）。
    #[test]
    fn identity_at_base_dpi() {
        for v in [0, 1, 2, 4, 10, 12, 18, 24, 48, 72, 480, 1440, 2560] {
            assert_eq!(px_from_epx(v, BASE_DPI), v);
            assert_eq!(epx_from_px(v, BASE_DPI), v);
        }
    }

    /// AC-8.1：96 / 120 / 144 / 192 dpi 下，host 长边折算回 Epx 恒为 480 ±2。
    #[test]
    fn host_len_round_trip_is_480_epx_within_2() {
        for dpi in [96u32, 120, 144, 192] {
            let px = px_from_epx(HOST_LEN_EPX, dpi);
            let back = epx_from_px(px, dpi);
            assert!(
                (back - HOST_LEN_EPX).abs() <= 2,
                "dpi={dpi}: {HOST_LEN_EPX} Epx -> {px} Px -> {back} Epx，超出 ±2"
            );
        }
    }

    /// 歌词字号在 96/120/144/192 dpi 下折算后恒为 19 / 16 Epx（v1.11.1 的口径）。
    #[test]
    fn lyric_font_is_19_17_epx_at_every_dpi() {
        for dpi in [96u32, 120, 144, 192] {
            for (epx, name) in [(LYRIC_CUR_EPX, "当前行"), (LYRIC_NEXT_EPX, "下一行")] {
                let px = px_from_epx(epx, dpi);
                let back = epx_from_px(px, dpi);
                assert_eq!(back, epx, "dpi={dpi} {name}: {px} Px 折回 {back} Epx");
            }
        }
    }

    /// 往返误差不超过 1 Epx（四舍五入的必然上界）。
    #[test]
    fn round_trip_error_at_most_one_epx() {
        for dpi in [96u32, 100, 120, 125, 144, 150, 175, 192, 200, 225] {
            for epx in 0..=600 {
                let back = epx_from_px(px_from_epx(epx, dpi), dpi);
                assert!((back - epx).abs() <= 1, "dpi={dpi} epx={epx}: 往返成 {back}");
            }
        }
    }

    /// 换算必须单调：DPI 越高，同一 Epx 折出的 Px 不会更小。
    #[test]
    fn px_is_monotonic_in_dpi() {
        for epx in [1, 2, 4, 12, 18, 24, 48, 96, 480] {
            let mut prev = px_from_epx(epx, 96);
            for dpi in [100u32, 120, 144, 168, 192, 216, 240, 288] {
                let cur = px_from_epx(epx, dpi);
                assert!(cur >= prev, "epx={epx} dpi={dpi}: {cur} < {prev}");
                prev = cur;
            }
        }
    }

    #[test]
    fn dpi_or_base_guards_zero() {
        assert_eq!(dpi_or_base(0), BASE_DPI);
        assert_eq!(dpi_or_base(144), 144);
    }

    /// 封面显示内缩：96dpi 下 48 - 2×2 = 44，占地常量 COVER_EDGE_EPX 不变。
    /// 证伪：把 COVER_DISPLAY_INSET_EPX 改成 0 ⇒ 显示边长 48 ≠ 44 ⇒ 红。
    #[test]
    fn cover_display_inset_keeps_footprint() {
        assert_eq!(COVER_DISPLAY_INSET_EPX, 2);
        let draw_edge = COVER_EDGE_EPX - 2 * px_from_epx(COVER_DISPLAY_INSET_EPX, 96);
        assert_eq!(COVER_EDGE_EPX, 48, "占地不变");
        assert_eq!(draw_edge, 44, "96dpi 显示边长应为 44");
        // 高 DPI 按比例放大内缩，占比恒定。
        let draw_edge_144 = COVER_EDGE_EPX * 144 / 96 - 2 * px_from_epx(COVER_DISPLAY_INSET_EPX, 144);
        assert_eq!(draw_edge_144, 66, "144dpi 显示边长应为 72-6=66");
    }

    /// §5.2 / v0.4 的常量值必须与规格逐项一致（防止有人改常量时不动文档）。
    #[test]
    fn spec_numbers_are_pinned() {
        assert_eq!(SHORT_EDGE_EPX, 48);
        assert_eq!(COVER_EDGE_EPX, 48);
        assert_eq!(HOST_LEN_EPX, 480);
        assert_eq!(SPECTRUM_LEN_EPX, 96);
        assert_eq!(LYRIC_CUR_EPX, 19);
        assert_eq!(LYRIC_NEXT_EPX, 16, "v1.11.1：小字再小一档，默认 19/16");
        // v0.3 的核心结论在 v0.4 继续成立：带宽必须**等于**字宽，否则墨迹永久偏左。
        assert_eq!(LYRIC_CUR_CROSS_EPX, LYRIC_CUR_EPX);
        assert_eq!(LYRIC_NEXT_CROSS_EPX, LYRIC_NEXT_EPX);
        assert_eq!(LYRIC_COLUMN_GAP_EPX, 4);
        assert_eq!(LYRIC_MAIN_GAP_EPX, 2, "竖排主字距 2 Epx（用户要加一点，别加大字号）");
        assert_eq!(LYRIC_NEXT_SHIFT_EPX, 2);
        assert_eq!(LYRIC_CROSS_MARGIN_EPX, 4);
        // v1.11.1：下一行再小 1 Epx 后，两行带宽 + 列间隙 = 19 + 4 + 16 = 39，
        // 比旧口径 40 少 1（旧规格恒等式随之更新）；仍小于短边 − 两侧留白 = 40，绝不溢出。
        // 这是**纯 Epx 恒等式**，与逐 DPI 的取整无关；竖向实际落位由 `layout::build()` 居中推导。
        assert_eq!(
            LYRIC_CUR_CROSS_EPX + LYRIC_COLUMN_GAP_EPX + LYRIC_NEXT_CROSS_EPX,
            39,
            "19 + 4 + 16 = 39（v1.11.1 小字小 3 号）"
        );
        // 纯常量恒等式：放进 const 块在编译期求值（不通过就直接编译失败）。
        const {
            assert!(
                LYRIC_CUR_CROSS_EPX + LYRIC_COLUMN_GAP_EPX + LYRIC_NEXT_CROSS_EPX
                    <= SHORT_EDGE_EPX - 2 * LYRIC_CROSS_MARGIN_EPX,
                "39 不超过旧留白预算 40"
            );
        }
        // §5.2「内容间距 2–4」
        assert!((2..=4).contains(&SPACING_EPX));
    }

    /// 96 dpi 下主轴三段（封面 / 频谱 / 歌词）加默认间距（频谱-歌词为 0）正好等于 host 480。
    ///
    /// 控制区删掉之后主轴只剩三段，**只有两种情况**：
    /// - 歌词可见（默认间距）：`48 + 2 + 96 + 334 = 480`
    /// - 歌词隐藏：`48 + 2 + 96 + ？ = 146` 之后没有第四段
    ///
    /// 这条钉住的是「歌词区吃掉所有剩下的空间」这个不变量。
    #[test]
    fn main_axis_fills_host_at_96dpi() {
        let gap = px_from_epx(SPACING_EPX, BASE_DPI);
        let cover = px_from_epx(SHORT_EDGE_EPX, BASE_DPI);
        let spectrum = px_from_epx(SPECTRUM_LEN_EPX, BASE_DPI);
        let lyrics = HOST_LEN_EPX - cover - gap - spectrum;
        assert_eq!(lyrics, 334, "歌词区必须是 480 − 48 − 2 − 96");
        assert_eq!(cover + gap + spectrum + lyrics, HOST_LEN_EPX);
    }
}
