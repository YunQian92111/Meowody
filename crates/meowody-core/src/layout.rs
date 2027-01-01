// SPDX-License-Identifier: GPL-3.0-only
//! §5.4 的布局纯函数。
//!
//! 需求 §5.4 要求：`compute_layout(input: &LayoutInput) -> LayoutOutput`，
//! 「无 IO、无 unsafe、无全局状态」，单测直接喂 `LayoutInput`、断言 `LayoutOutput`，
//! 不碰窗口、不碰 Win32（AC-NF6.1）。
//!
//! # 坐标系
//!
//! 输出矩形一律是 **host 客户区的屏幕朝向坐标**（左上原点、X 向右、Y 向下、单位 Px），
//! 即：横排时客户区是 `host_len × thickness`，竖排时是 `thickness × host_len`。
//! 旋转**不在这里做**——`rotation_deg` 只告诉渲染层转多少度（§5.3），
//! 这样布局数学与旋转矩阵互不干扰，两者都能各自单测。
//!
//! # 主轴 / 交叉轴
//!
//! 内容沿「主轴」（长边）排列，元素厚度沿「交叉轴」。内部先用抽象的
//! `(main, cross)` 计算，最后按 [`Orientation`] 映射到 `x/y`，避免在四向布局里
//! 写四份近乎重复的代码。

use crate::geometry::{Orientation, PhysicalEdge, Rect, Rotation, TaskbarEdge};
use crate::units::{LYRIC_CUR_EPX, LYRIC_NEXT_EPX, SPECTRUM_LEN_EPX, px_from_epx};

/// 批次 6：横排歌词两行之间的**墨迹间隙**（Epx）。
///
/// 批次 6 起横排两行按**墨迹**（`line_px = font_px` 时墨迹占字号 − 1 Px 行高，见
/// `meowody-app` 的歌词渲染）围绕封面中心摆放大字，而不是按行盒居中。旧 96dpi、
/// 21/19 Px 字号下：墨迹块 = 20 + 2 + 18 = 40 Px，在 48 Px 短边里居中 →
/// 墨迹 4..23 / 26..43。v1.11.1 小字再小一档（21/18）并比旧槽顶再上提 1 Epx（见
/// [`LYRIC_ROW_NEXT_LIFT_EPX`]）：大字保持 4..24 槽位不动，小字槽 25..42、与大字墨迹间隙 1px。
pub const LYRIC_ROW_INK_GAP_EPX: i32 = 2;

/// 批次 6：横排歌词墨迹底边距下限（Epx）。
///
/// ROADMAP 批次 6 第 2 条「底边距不小于 4px」。`next_line_offset_epx` 把下一行往
/// 物理边界推时不得越过这条线；v1.11.1 小字收小（19/16）且默认上提 1px 后，96dpi
/// 无错开时小字底距 8px、错开量可真实生效到上限，最多推到墨迹底 44（底距 4px）。
pub const LYRIC_ROW_SAFE_EPX: i32 = 4;

/// v1.11.1：横排时小字（下一行）相对既有排版向当前大字方向上提的 Epx（1 Epx）。
///
/// 用户反馈（2026-12-23）：「小字有点受影响，把小字往上挪一点点，并且将小字再小一个字号」。
/// - 只动小字：当前行槽位完全不变；小字字号由 [`crate::LYRIC_NEXT_DELTA_EPX`] 2 → 3 再小一档，
///   这里再把小字朝大字的屏幕方向提 1 Epx（Bottom 向上 y−、Top 向下 y+，仍保持上下镜像）。
/// - 1 Epx = 96dpi 的 1px / 120dpi 的 1px / 144dpi 的 2px / 192dpi 的 2px，按物理像素四舍五入。
/// - 从既有墨迹间隙 2 Epx 中借 1 Epx：实际小字与大字墨迹间隙 ≥ 1px，不会相互压字。
/// - 与「小字再小一号」一起，小字底缘相对 v1.11.1 初版上收约 2 Epx，给底边声波峰值留出净空。
/// - 竖排为左右列，不适用「往上」；只随字号差值收窄一档。
pub const LYRIC_ROW_NEXT_LIFT_EPX: i32 = 1;

/// `compute_layout` 的输入（§5.4 原样）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutInput {
    /// 任务栏贴在哪条边。
    pub edge: TaskbarEdge,
    /// 任务栏所在显示器的 DPI（96 为基准）。
    pub dpi: u32,
    /// host 长边，**物理像素**（M3 侧按 §3 换算好后传进来）。
    pub host_len_px: i32,
    /// host 短边 / 厚度，**物理像素**。
    pub host_thickness_px: i32,
    /// 歌词是否可见。
    ///
    /// # v0.4 起这个字段的含义变了（不只管「有没有歌词」）
    ///
    /// 它现在是「**歌词区值不值得画**」的结论，由上层算好传进来：
    /// 歌词区长度 ≤ 96 Epx 时上层传 `false`（用户 m03097「歌词缩短到跟频谱一样长
    /// 也就是96之后直接隐藏歌词」）。
    ///
    /// **判据不进 `build()`**：`build()` 是纯几何，不该藏策略。
    /// 上层把它算好后，这里只负责「歌词区占不占那 2 Epx 间距」与「几何给不给歌词」。
    ///
    /// 注意：`false` **只影响画不画，不影响算时间**（`build_lyrics` 仍照跑）——
    /// AF 的 `Hidden` 单例实机 bug 就是「隐藏时停止了时间推进」，
    /// 表现为「歌词区缩小 → 歌词卡死在那一句 → 放大回来时永远回不来」。
    pub lyrics_visible: bool,
    /// 歌词当前行字号（Epx，96dpi 基准）。A-6 字号设置项：跨带宽与字号同源，
    /// **必须一起变**，否则「带宽大字号小」会让墨迹永久偏在带内一侧。
    pub lyric_cur_epx: i32,
    /// 歌词下一行字号（Epx，96dpi 基准），恒为当前行减 3（v1.11.1 用户反馈）。
    pub lyric_next_epx: i32,
    /// 组件间距与微调（批次 4a）。默认均衡档 = 批次 3 的既有几何。
    pub spacing: crate::config::LyricsSpacingConfig,
}

impl Default for LayoutInput {
    fn default() -> Self {
        Self {
            edge: TaskbarEdge::Bottom,
            dpi: crate::units::BASE_DPI,
            host_len_px: crate::units::HOST_LEN_EPX,
            host_thickness_px: crate::units::SHORT_EDGE_EPX,
            lyrics_visible: true,
            lyric_cur_epx: LYRIC_CUR_EPX,
            lyric_next_epx: LYRIC_NEXT_EPX,
            spacing: crate::config::LyricsSpacingConfig::default(),
        }
    }
}

/// `compute_layout` 的输出（§5.4 原样，字段一个不多一个不少）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutOutput {
    /// 封面整块（正方形，边长 = host 短边 = 48；圆角矩形，不再旋转）。
    pub cover: Rect,
    /// 频谱。
    pub spectrum: Rect,
    /// 歌词当前行。
    pub lyrics_cur: Rect,
    /// 歌词下一行。
    pub lyrics_next: Rect,
    /// 旋转角度：0 / 90 / -90（§5.3）。
    pub rotation_deg: i32,
}

impl LayoutOutput {
    /// 全零输出，用于非法输入（host 尺寸 ≤0）。
    pub const EMPTY: Self = Self {
        cover: Rect::ZERO,
        spectrum: Rect::ZERO,
        lyrics_cur: Rect::ZERO,
        lyrics_next: Rect::ZERO,
        rotation_deg: 0,
    };

    /// 旋转枚举（与 `rotation_deg` 同源）。
    pub fn rotation(&self) -> Rotation {
        match self.rotation_deg {
            90 => Rotation::Cw90,
            -90 => Rotation::Ccw90,
            _ => Rotation::None,
        }
    }
}

/// 布局降级信息。§5.4 规定的 `LayoutOutput` 里没有这个字段（不要改它的形状），
/// 所以单独给一个伴随函数，供 M3 写「降级日志」（AC-8.3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LayoutReport {
    /// 是否发生了压缩（间隙不足，`host_len_px` 装不下理想尺寸）。
    pub degraded: bool,
    /// 理想情况下需要的主轴长度（Px）。`degraded` 时 > `host_len_px`。
    pub ideal_main_len_px: i32,
    /// 频谱是否因间隙不足被压到低于 `ratio` 的比例。
    pub spectrum_clamped: bool,
    /// 歌词是否因间隙不足被压到 0。
    pub lyrics_clamped: bool,
}

/// §5.4 规定的布局入口：纯函数，无 IO、无 unsafe、无全局状态。
pub fn compute_layout(input: &LayoutInput) -> LayoutOutput {
    compute_layout_with_report(input).0
}

/// 同 [`compute_layout`]，额外返回降级信息（AC-8.3 的日志需要）。
pub fn compute_layout_with_report(input: &LayoutInput) -> (LayoutOutput, LayoutReport) {
    let horiz = input.edge.orientation() == Orientation::Horizontal;
    let dpi = crate::units::dpi_or_base(input.dpi);
    let main_len = input.host_len_px;
    let cross_len = input.host_thickness_px;

    // 退化输入：直接给空输出，不 panic、不产出负尺寸。
    if main_len <= 0 || cross_len <= 0 {
        return (
            LayoutOutput {
                rotation_deg: input.edge.rotation().degrees(),
                ..LayoutOutput::EMPTY
            },
            LayoutReport {
                degraded: true,
                ideal_main_len_px: 0,
                ..LayoutReport::default()
            },
        );
    }

    let gap = px_from_epx(i32::from(input.spacing.effective_cover_spectrum_gap_epx()), dpi).max(0);
    let spectrum_lyrics_gap = px_from_epx(i32::from(input.spacing.effective_spectrum_lyrics_gap_epx()), dpi).max(0);
    let cover_edge = cross_len; // §5.2：封面整块边长 = 短边（含环）
    let ideal_spectrum = px_from_epx(SPECTRUM_LEN_EPX, dpi).max(0); // 固定 96，不再按比例

    // 主轴分段（v0.4 起只有**三段**）：封面 | 间距 | 频谱 | [间距] | 歌词
    //
    // # 只有一个无条件间距，别沿用 v0.3 的 `n_gaps_before_lyrics = 2`
    //
    // v0.3 是四段（封面|控制区|频谱|歌词），那两个间距都无条件存在。
    // 现在控制区整个删了，三段之间只剩「封面-频谱」一个无条件间距；
    // 「频谱-歌词」那个只在歌词**真的有长度**时才有意义。
    //
    // 照抄旧算式会**多算 2 Epx**（96 dpi），症状是「拿到 480 却只排出 478」
    // 或「歌词区 330 而不是 332」——两者都只差 2，肉眼几乎看不出，
    // 但会让 `lyrics_len` 恒少一个字的位置。
    //
    // # 优先级：频谱先保 96，歌词让到 0，**都让完了**才压频谱
    //
    // 用户明确要「频谱 96」（m03093），而歌词是「有就显示、没就隐藏」的附属性内容。
    // 所以顺序必须是：
    // 1. 先看「封面 + 间距 + 频谱 96」够不够 —— 够就歌词吃剩下的；
    // 2. 不够 ⇒ 歌词让到 0，再看 96 够不够；
    // 3. 还不够 ⇒ 才压频谱。
    //
    // B1'（2026-12-12 用户裁决）移除了「频谱-歌词」间距，所以「封面 + 间距 + 频谱」
    // 恒为 `48 + 2 + 96 = 146`，歌词区直接接在频谱末端。146 档时歌词区长度为 0，
    // 正好卡在「歌词让到 0」的边界上（见下方 `lyrics_len <= 0` 的降级判定）。
    // 歌词不可见（视频类应用）时从一开始就不占歌词区，与「让到 0」是两种不同语义。
    //
    // 这两种情况必须分开：`lyrics_visible == false` 是上层裁决「这块不值得画」，
    // 而「让到 0」是空间不够的降级。前者 `lyrics_clamped` 应当为 false
    // （不是降级，是正常隐藏），后者才为 true（真降级）。
    if !input.lyrics_visible {
        let fixed = cover_edge + gap;
        let avail = main_len - fixed;
        let (spectrum_len, spectrum_clamped) = if avail >= ideal_spectrum {
            (ideal_spectrum, false)
        } else {
            (avail.max(0), true)
        };
        let (out, _) = build(
            input,
            horiz,
            main_len,
            cross_len,
            dpi,
            cover_edge,
            gap,
            0,
            spectrum_len,
            0,
        );
        let ideal_main_len_px = fixed + ideal_spectrum;
        return (
            out,
            LayoutReport {
                degraded: spectrum_clamped || ideal_main_len_px > main_len,
                ideal_main_len_px,
                spectrum_clamped,
                lyrics_clamped: false,
            },
        );
    }

    let fixed_with_lyrics = cover_edge + gap + spectrum_lyrics_gap;
    let (spectrum_len, lyrics_len, spectrum_clamped, lyrics_clamped) = if main_len >= fixed_with_lyrics + ideal_spectrum
    {
        // 全景模式：歌词吃剩下的一切。
        // B1' 后「频谱-歌词」间距已移除，`fixed_with_lyrics` 只剩封面-频谱一个间距。
        // 边界情形：`main_len` 正好等于 `fixed + ideal_spectrum`（如 146 档）时
        // `lyrics_len == 0`，歌词放不下 ⇒ 必须置 `lyrics_clamped`（降级），
        // 否则「想要歌词却拿到 0 长度」会漏报降级。
        let mut lyrics_len = main_len - fixed_with_lyrics - ideal_spectrum;
        // 固定歌词框宽度（4a）：只收窄歌词槽，剩余空间留在槽尾；绝不放大到超出可用值。
        let fixed_box = px_from_epx(i32::from(input.spacing.lyric_box_width_epx), dpi).max(0);
        if input.spacing.lyric_box_width_epx > 0 && fixed_box > 0 && lyrics_len > 0 {
            lyrics_len = lyrics_len.min(fixed_box);
        }
        (ideal_spectrum, lyrics_len, false, lyrics_len <= 0)
    } else {
        // 歌词先让到 0（并收回它那个间距）
        let fixed_no_lyrics = cover_edge + gap;
        let avail = main_len - fixed_no_lyrics;
        if avail >= ideal_spectrum {
            // 频谱保住了，只是歌词被让到 0 —— 这是**降级**（歌词本该可见却放不下）
            (ideal_spectrum, 0, false, true)
        } else {
            // 连频谱都保不住：夹到可用长度（可能是负数 ⇒ 0）
            (avail.max(0), 0, true, true)
        }
    };

    let (out, next_hidden) = build(
        input,
        horiz,
        main_len,
        cross_len,
        dpi,
        cover_edge,
        gap,
        spectrum_lyrics_gap,
        spectrum_len,
        lyrics_len,
    );
    let lyrics_clamped = lyrics_clamped || next_hidden;

    // 走到这里说明 `lyrics_visible == true`：理想长度须与 `fixed_with_lyrics`
    // 及 `build()` 的 `lyrics_main` 同口径，包含封面-频谱与频谱-歌词两个间距
    // （后者默认 0，但预设/用户微调可 >0，见 `effective_spectrum_lyrics_gap_epx`）。
    let ideal_main_len_px = cover_edge + gap + spectrum_lyrics_gap + ideal_spectrum;
    (
        out,
        LayoutReport {
            degraded: spectrum_clamped || lyrics_clamped || ideal_main_len_px > main_len,
            ideal_main_len_px,
            spectrum_clamped,
            lyrics_clamped,
        },
    )
}

/// 把 `(main, cross)` 映射成屏幕朝向的 `Rect`。
#[allow(clippy::too_many_arguments)]
fn seg(horiz: bool, main_start: i32, main_len: i32, cross_start: i32, cross_len: i32) -> Rect {
    if horiz {
        Rect::from_xywh(main_start, cross_start, main_len, cross_len)
    } else {
        Rect::from_xywh(cross_start, main_start, cross_len, main_len)
    }
}

/// 依据已算好的主轴长度，产出各类矩形。
#[allow(clippy::too_many_arguments)]
fn build(
    input: &LayoutInput,
    horiz: bool,
    main_len: i32,
    cross_len: i32,
    dpi: u32,
    cover_edge: i32,
    gap: i32,
    spectrum_lyrics_gap: i32,
    spectrum_len: i32,
    lyrics_len: i32,
) -> (LayoutOutput, bool) {
    let edge = input.edge;
    let physical = edge.physical_edge();

    // 主轴游标。v0.4 起只有三段：封面 | 间距 | 频谱 | 歌词。
    //
    // # B1'：移除「频谱-歌词」间距（2026-12-12 用户裁决）
    //
    // 原布局在频谱与歌词之间留 2 Epx 间距（歌词槽起点 148）。实测发现频谱墨迹
    // 真实延伸到 y145，歌词上移到 132 会压到频谱；用户裁决「保持频谱 96，
    // B1' 只上移 2px」——即**去掉频谱-歌词那个间距**，歌词槽起点 148 → 146，
    // 紧贴频谱末端。频谱本身（96 Epx）与 AC-4.4 完全不受影响。
    let cover_main = 0;
    let spectrum_main = cover_main + cover_edge + gap;
    // 歌词紧贴频谱末端，不再有独立间距。歌词隐藏时 `lyrics_len == 0`，
    // `lyrics_main` 算到哪儿都无所谓（歌词矩形是 `Rect::ZERO`）。
    let lyrics_main = spectrum_main + spectrum_len + spectrum_lyrics_gap;

    let cover = seg(horiz, cover_main, cover_edge, 0, cross_len);

    // 频谱横跨整个交叉轴。
    let spectrum = seg(horiz, spectrum_main, spectrum_len.max(0), 0, cross_len);

    // 歌词两行：横排上下堆叠、竖排左右并排；**贴近物理边界的那一行是 `next`**（§5.3）。
    //
    // # v0.3：交叉轴不再等分，按字号分配带宽（AC-5.4）
    //
    // 用户原话「当前歌词不是字体更大一点吗 那就给他更宽一点点的空间 下一行歌词
    // 字体小就占小一点地方」。但**别的 DPI 会折出不等于 cross_len 的一对**：
    // `px_from_epx` 逐项四舍五入，120 dpi 下 18→23、16→20，和是 43 < 60（cross_len），
    // 144 dpi 下 18→27、16→24，和是 51 < 72 —— 现在两项**总是小于** cross_len，
    // 余下的空间要靠居中吃掉。
    //
    // # v0.4：带宽 = 字宽（v0.3 的核心结论，继续成立）
    //
    // 带宽只是「能用多宽」，而 `TextAlign::Start` 从带左端起排。带宽大于字宽时
    // 带内右侧留空，墨迹中心永久偏左 —— 加多少边距都只是挪「带」，挪不动墨迹。
    // 所以 `LYRIC_*_CROSS_EPX == LYRIC_*_EPX`，两者由 `units.rs` 的断言钉死。
    //
    // 两带在交叉轴上的落位：
    // 1. **当前行**落在「两带整块居中」的位置上，一个像素都不随微调移动；
    // 2. **下一行**再单独朝物理边界多挪 `LYRIC_NEXT_SHIFT_EPX`。
    //
    // 方向按**物理边界**取而不是坐标原点：同是「朝边挪」，Bottom 停靠是往下、
    // Top 停靠是往上。按坐标统一加会让两向差出 2×shift，
    // `top_is_vertical_mirror_of_bottom` 直接红（实测 y 30 vs 29）。
    // A-6：带宽必须与字号同源（`LYRIC_*_CROSS_EPX == LYRIC_*_EPX`），
    // 否则字号调小后墨迹会永久偏在带宽的靠边一侧。
    let cur_w = px_from_epx(input.lyric_cur_epx, dpi).max(0);
    let next_w = px_from_epx(input.lyric_next_epx, dpi).max(0);
    let shift = input.spacing.next_line_offset_px(dpi).max(0);

    let (cur_cross, next_cross, hide_next) = if horiz {
        // # 批次 6：横排两行按**墨迹**居中（ROADMAP 批次 6 第 2 条）
        //
        // 旧式把行盒（高 = 字号）整块居中、行距 = 竖排列间距（4 Epx），结果墨迹块
        // 上重下轻（实测 96dpi：墨迹 2..21 / 26..43，底距 5、顶距 2）。批次 6 改为：
        //   · 墨迹高 = 字号 − 1 Px（`line_px = font_px`，实测墨迹占满前 font−1 行）；
        //   · 墨迹间隙固定 2 Epx（实测规格 L1 墨迹 4..24、L2 26..44 → 间隙 2）；
        //   · 大字槽位仍按 v1.11.1 初版的两行墨迹块（旧小字 = 新小字 + 1 Epx）居中，**纹丝不动**；
        //   · v1.11.1：实际小字用更小一档的新字号，再向当前行方向 lift 1 Epx（从 2 Epx 间隙里借）；
        //   · 底边距 ≥ 4 Epx：`next_line_offset_epx` 往物理边界推时被这条线截住。
        // 96dpi、21/19 字号：墨迹 20 + 2 + 18 = 40 → 顶 4 → 墨迹 4..23 / 26..43，
        // 底距 48 − 44 = 4；行盒（高 = 字号）落在 4..25 / 26..45。
        let cur_ink = (cur_w - 1).max(1);
        let next_ink = (next_w - 1).max(1);
        let row_gap = px_from_epx(LYRIC_ROW_INK_GAP_EPX, dpi).max(1);
        let lift = px_from_epx(LYRIC_ROW_NEXT_LIFT_EPX, dpi).max(0);
        // 居中锚点仍用旧小字字号（next + 1 Epx）的墨迹高：小字再小一档后若用新高度重新居中，
        // 大字在部分 DPI 会被取整推下 1px；这里让大字保持原槽位一个像素都不动，只动小字。
        let baseline_next_w = px_from_epx(input.lyric_next_epx.saturating_add(1), dpi).max(0);
        let baseline_next_ink = (baseline_next_w - 1).max(1);
        let ink_block = cur_ink + row_gap + baseline_next_ink;
        let ink_top = ((cross_len - ink_block) / 2).max(0);
        let safe = px_from_epx(LYRIC_ROW_SAFE_EPX, dpi).max(0);
        // 小字默认比旧版上提 lift：共享 row_gap 的 1 Epx，实际墨迹间隙 ≥ 1px，绝不压到大字。
        let base_next_top = (ink_top + cur_ink + row_gap)
            .saturating_sub(lift)
            .max(ink_top + cur_ink);
        // 先在「边界在坐标末端」的坐标系里算一遍，再整体镜像给 Top。
        // 不能两向各算一遍：`/ 2` 向下取整会让两向各取整一次而差 1 Px；取镜像严格自洽。
        let max_next_top = (cross_len - safe - next_ink).max(0);
        let next_top = (base_next_top + shift)
            .min(max_next_top.max(base_next_top))
            .max(base_next_top);
        let (cur_y, next_y) = match physical {
            PhysicalEdge::Bottom => (ink_top, next_top),
            // 行盒高 = 字号：Bottom 的墨迹顶 == 行盒顶，镜像时行盒底对齐镜像后的墨迹底。
            PhysicalEdge::Top => (
                (cross_len - (ink_top + cur_ink)).max(0),
                (cross_len - (next_top + next_ink)).max(0),
            ),
            PhysicalEdge::Right | PhysicalEdge::Left => unreachable!("横排只有 Top / Bottom"),
        };
        (cur_y, next_y, false)
    } else {
        // 竖排（UI_SPEC v2.1 §3.1）：交叉轴 48 Epx 内「外安全优先」确定性游标排布。
        // 从物理屏幕边往内：safe_outer(4 Epx) → next 槽 → col_gap_eff → cur 槽 → safe_inner(2 Epx)。
        // 降级顺序：压缩 safe_inner→0 → col_gap_eff→2 Epx → 仍放不下则隐藏 next（w=0，置 clipped）。
        let safe_outer = px_from_epx(4, dpi).max(0);
        let safe_inner = px_from_epx(2, dpi).max(0);
        let min_gap = px_from_epx(2, dpi).max(1);
        let config_gap = input.spacing.column_gap_px(dpi).max(0) + shift;
        let fits = |inner: i32, gap: i32| safe_outer + next_w + gap + cur_w + inner <= cross_len;
        let remain_with_inner = cross_len - safe_outer - next_w - cur_w - safe_inner;
        let (gap_eff, hide_next) = if remain_with_inner >= 0 {
            let mut gap = config_gap.min(remain_with_inner);
            if remain_with_inner >= min_gap {
                gap = gap.max(min_gap.min(remain_with_inner));
            }
            (gap, false)
        } else if fits(0, config_gap) {
            (config_gap, false)
        } else if fits(0, min_gap) {
            (min_gap, false)
        } else {
            (0, true)
        };
        if hide_next {
            // 下一行隐藏；当前行靠内安全边摆放，永不越界。
            let cur_d = (cross_len - safe_inner - cur_w).max(0);
            let cur_x = match physical {
                PhysicalEdge::Left => cur_d,
                PhysicalEdge::Right => cross_len - (cur_d + cur_w),
                _ => unreachable!("竖排只有 Left / Right"),
            };
            (cur_x, 0, true)
        } else {
            let next_d = safe_outer;
            let cur_d = safe_outer + next_w + gap_eff;
            match physical {
                // 左任务栏物理边在左：next 在外（靠左），cur 在内（靠右）。
                PhysicalEdge::Left => (cur_d, next_d, false),
                // 右任务栏严格按 x' = cross_px − (x + w) 镜像。
                PhysicalEdge::Right => (cross_len - (cur_d + cur_w), cross_len - (next_d + next_w), false),
                PhysicalEdge::Bottom | PhysicalEdge::Top => unreachable!("竖排只有 Left / Right"),
            }
        }
    };
    let hide_next = !horiz && lyrics_len > 0 && hide_next;
    let (lyrics_cur, lyrics_next) = if lyrics_len > 0 {
        let next_rect = if hide_next {
            Rect::ZERO
        } else {
            seg(horiz, lyrics_main, lyrics_len, next_cross, next_w)
        };
        (seg(horiz, lyrics_main, lyrics_len, cur_cross, cur_w), next_rect)
    } else {
        (Rect::ZERO, Rect::ZERO)
    };

    // 硬约束：任何矩形都不得超出 host 客户区（AC-8.3「不出现超出任务栏矩形的窗口」）。
    let bounds = if horiz {
        Rect::from_xywh(0, 0, main_len, cross_len)
    } else {
        Rect::from_xywh(0, 0, cross_len, main_len)
    };

    (
        LayoutOutput {
            cover: cover.clamp_within(&bounds),
            spectrum: spectrum.clamp_within(&bounds),
            lyrics_cur: lyrics_cur.clamp_within(&bounds),
            lyrics_next: lyrics_next.clamp_within(&bounds),
            rotation_deg: edge.rotation().degrees(),
        },
        hide_next,
    )
}

/// 歌词字号的 Px（AC-5.3 / AC-MD1.3）。
///
/// 用常量字号的便捷入口（绝大多数调用点、以及不关心配置的测试）。
/// 设置项走 [`lyric_font_px_from`]。
pub fn lyric_font_px(dpi: u32) -> (i32, i32) {
    lyric_font_px_from(LYRIC_CUR_EPX, LYRIC_NEXT_EPX, dpi)
}

/// 按给定的 Epx 字号换算成 Px（A-6 字号设置项）。
///
/// `cur_epx` / `next_epx` 由 `Config::lyric_cur_epx` 与 `Config::lyric_next_epx()`
/// 提供（后者恒为前者减 3，已在配置层夹取）。这里只做单位换算，不做范围判断。
pub fn lyric_font_px_from(cur_epx: i32, next_epx: i32, dpi: u32) -> (i32, i32) {
    let dpi = crate::units::dpi_or_base(dpi);
    (px_from_epx(cur_epx, dpi), px_from_epx(next_epx, dpi))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LYRIC_CUR_EPX_DEFAULT;
    use crate::units::{BASE_DPI, HOST_LEN_EPX, SHORT_EDGE_EPX, SPACING_EPX};

    fn input(edge: TaskbarEdge, dpi: u32) -> LayoutInput {
        LayoutInput {
            lyric_cur_epx: LYRIC_CUR_EPX,
            lyric_next_epx: LYRIC_NEXT_EPX,
            edge,
            dpi,
            host_len_px: px_from_epx(HOST_LEN_EPX, dpi),
            host_thickness_px: px_from_epx(SHORT_EDGE_EPX, dpi),
            ..LayoutInput::default()
        }
    }

    fn host_bounds(input: &LayoutInput) -> Rect {
        if input.edge.orientation() == Orientation::Horizontal {
            Rect::from_xywh(0, 0, input.host_len_px, input.host_thickness_px)
        } else {
            Rect::from_xywh(0, 0, input.host_thickness_px, input.host_len_px)
        }
    }

    fn all_rects(out: &LayoutOutput) -> Vec<(&'static str, Rect)> {
        vec![
            ("cover", out.cover),
            ("spectrum", out.spectrum),
            ("lyrics_cur", out.lyrics_cur),
            ("lyrics_next", out.lyrics_next),
        ]
    }

    /// 主轴区间 `(起点, 终点)`。
    fn main_span(horiz: bool, r: Rect) -> (i32, i32) {
        if horiz { (r.x, r.right()) } else { (r.y, r.bottom()) }
    }

    // ---------- §5.1 四向矩阵 ----------

    /// AC-6.1 的可单测部分：四向都能产出非空、且在 host 之内的四类内容。
    #[test]
    fn four_directions_produce_all_content_within_bounds() {
        for edge in TaskbarEdge::ALL {
            for dpi in [96u32, 120, 144, 192] {
                let inp = input(edge, dpi);
                let out = compute_layout(&inp);
                let bounds = host_bounds(&inp);
                for (name, r) in all_rects(&out) {
                    assert!(!r.is_empty(), "{edge:?}@{dpi}: {name} 为空");
                    assert!(r.is_within(&bounds), "{edge:?}@{dpi}: {name} 越界 {r:?} vs {bounds:?}");
                }
            }
        }
    }

    /// 主轴三段（封面 → 频谱 → 歌词）必须有序、不重叠、且**无空洞**。
    ///
    /// # 为什么必须查「无空洞」而不只是「不重叠」
    ///
    /// 只查不重叠的话，把歌词区算少 2 Px（v0.3 的 `n_gaps_before_lyrics = 2`
    /// 照抄过来的后果）仍然会通过 —— 多出来的 2 Px 只是变成了一段空白，
    /// 不重叠、不越界、看着一切正常，只有一屏字数会莫名少一个。
    /// 所以这里查的是**实际间距 == 设计间距**。
    ///
    /// # B1' 后「频谱-歌词」间距为 0
    ///
    /// 2026-12-12 用户裁决移除该间距，歌词紧贴频谱末端。封面↔频谱那个间距保留。
    #[test]
    fn main_axis_has_three_segments_with_no_holes() {
        for edge in TaskbarEdge::ALL {
            for dpi in [96u32, 120, 144, 192] {
                let inp = input(edge, dpi);
                let out = compute_layout(&inp);
                let horiz = edge.orientation() == Orientation::Horizontal;
                let gap = px_from_epx(SPACING_EPX, dpi);

                let (c0, c1) = main_span(horiz, out.cover);
                let (s0, s1) = main_span(horiz, out.spectrum);
                let (l0, l1) = main_span(horiz, out.lyrics_cur);

                assert_eq!(c0, 0, "{edge:?}@{dpi}: 封面必须从主轴起点开始");
                assert_eq!(c1, c0 + px_from_epx(SHORT_EDGE_EPX, dpi), "{edge:?}@{dpi}: 封面长度");
                assert_eq!(s0 - c1, gap, "{edge:?}@{dpi}: 封面↔频谱间距应为 {gap}");
                assert_eq!(
                    s1 - s0,
                    px_from_epx(SPECTRUM_LEN_EPX, dpi),
                    "{edge:?}@{dpi}: 频谱长度必须是固定 96 Epx"
                );
                assert_eq!(l0 - s1, 0, "{edge:?}@{dpi}: B1' 后频谱↔歌词无间距，应为 0");
                assert_eq!(
                    l1 - l0,
                    inp.host_len_px - (c1 - c0) - gap - (s1 - s0),
                    "{edge:?}@{dpi}: 歌词区必须吃掉主轴上剩下的全部长度"
                );
                assert_eq!(l1, inp.host_len_px, "{edge:?}@{dpi}: 歌词区末端必须贴齐 host 末端");
            }
        }
    }

    // ---------- 封面 ----------

    /// 封面始终正方形，边长 = 短边（盘 + 两倍环厚都在里面）。
    #[test]
    fn cover_is_square_with_short_edge() {
        for edge in TaskbarEdge::ALL {
            for dpi in [96u32, 120, 144, 192] {
                let inp = input(edge, dpi);
                let out = compute_layout(&inp);
                assert_eq!(out.cover.w, out.cover.h, "{edge:?}@{dpi}: 封面不是正方形");
                assert_eq!(out.cover.w, inp.host_thickness_px, "{edge:?}@{dpi}: 封面边长 ≠ 短边");
                assert_eq!(
                    out.cover.w,
                    px_from_epx(SHORT_EDGE_EPX, dpi),
                    "{edge:?}@{dpi}: 封面边长 ≠ 48 Epx"
                );
            }
        }
    }

    /// 48 Px 与 72 Px 两种厚度的任务栏（AC-MD3.1 的真实场景）都能出正确布局。
    #[test]
    fn works_for_48_and_72_px_thick_taskbars() {
        for thick in [48, 72] {
            let inp = LayoutInput {
                lyric_cur_epx: LYRIC_CUR_EPX,
                lyric_next_epx: LYRIC_NEXT_EPX,
                host_thickness_px: thick,
                ..input(TaskbarEdge::Bottom, BASE_DPI)
            };
            let out = compute_layout(&inp);
            assert_eq!(out.cover.w, thick);
            assert_eq!(out.cover.h, thick);
            assert!(out.spectrum.is_within(&host_bounds(&inp)));
        }
    }

    // ---------- AC-4.4 频谱固定 96 ----------

    /// AC-4.4（v0.4 口径）：频谱长边**恒为 96 Epx**，四向 × 四档 DPI 全部成立。
    #[test]
    fn ac_4_4_spectrum_is_96_epx_at_every_dpi_and_direction() {
        for edge in TaskbarEdge::ALL {
            for dpi in [96u32, 120, 144, 192] {
                let inp = input(edge, dpi);
                let out = compute_layout(&inp);
                let horiz = edge.orientation() == Orientation::Horizontal;
                let got = if horiz { out.spectrum.w } else { out.spectrum.h };
                assert_eq!(
                    got,
                    px_from_epx(SPECTRUM_LEN_EPX, dpi),
                    "{edge:?}@{dpi}: 频谱主轴长 {got} Px，应为 96 Epx 折算值"
                );
                // 交叉轴必须铺满短边（频谱是一整块，不是一条）
                let cross = if horiz { out.spectrum.h } else { out.spectrum.w };
                assert_eq!(cross, inp.host_thickness_px, "{edge:?}@{dpi}: 频谱未铺满交叉轴");
            }
        }
    }

    /// AC-4.4：频谱长度与歌词是否可见**无关**（歌词隐藏时它不跟着变长）。
    #[test]
    fn spectrum_length_independent_of_lyrics() {
        for dpi in [96u32, 120, 144, 192] {
            let mut a = input(TaskbarEdge::Bottom, dpi);
            a.lyrics_visible = true;
            let mut b = input(TaskbarEdge::Bottom, dpi);
            b.lyrics_visible = false;
            assert_eq!(
                compute_layout(&a).spectrum,
                compute_layout(&b).spectrum,
                "dpi={dpi}: 频谱不该因为歌词隐藏而改变"
            );
        }
    }

    /// 频谱固定 96 之后，host 再短也不缩频谱（除非短到连三段都放不下）。
    ///
    /// 这条是「歌词先让、频谱后压」这条优先级的直接判据：288 / 244 / 146 三档
    /// 都必须保持频谱完整，只有 < 146 才允许压。
    #[test]
    fn spectrum_keeps_96_down_to_the_shortest_level() {
        for host_epx in [480, 432, 360, 288, 244, 146] {
            let inp = LayoutInput {
                lyric_cur_epx: LYRIC_CUR_EPX,
                lyric_next_epx: LYRIC_NEXT_EPX,
                host_len_px: host_epx,
                lyrics_visible: host_epx > 244, // ≤96 歌词区就隐藏（上层判据）
                ..input(TaskbarEdge::Bottom, BASE_DPI)
            };
            let (out, _) = compute_layout_with_report(&inp);
            assert_eq!(
                out.spectrum.w, 96,
                "host={host_epx}: 频谱被压到 {} Px，应恒为 96",
                out.spectrum.w
            );
        }
    }

    // ---------- AC-5.4 歌词交叉轴 ----------

    /// 歌词两带（批次 6）：两行**墨迹**围绕短边中点居中、墨迹间隙 2 Epx、底距 ≥ 4 Epx；
    /// 当前行不随下一行的错开量移动，下一行朝物理边界挪但被安全边距截住，任何 DPI 下都不溢出。
    #[test]
    fn next_line_shifts_toward_edge_and_current_stays() {
        for edge in TaskbarEdge::ALL {
            let horiz = edge.orientation() == Orientation::Horizontal;
            if !horiz {
                continue;
            }
            for dpi in [96u32, 120, 144, 192] {
                // 居中判据在「无错开量」下成立；错开量本身由下面的间隙 / 底距断言约束。
                let centered = LayoutInput {
                    spacing: crate::config::LyricsSpacingConfig {
                        next_line_offset_epx: 0,
                        ..crate::config::LyricsSpacingConfig::default()
                    },
                    ..input(edge, dpi)
                };
                let out = compute_layout(&centered);
                let cross_len = px_from_epx(SHORT_EDGE_EPX, dpi);
                // 墨迹：`line_px = font_px` 时墨迹占行盒顶部 font−1 行。
                let cur_font = out.lyrics_cur.h;
                let next_font = out.lyrics_next.h;
                let cur_ink = (cur_font - 1).max(1);
                let next_ink = (next_font - 1).max(1);
                let cur_ink_top = out.lyrics_cur.y;
                let next_ink_top = out.lyrics_next.y;

                // (1) 大字（当前行）保持旧两行块围绕短边中点居中、位置一个像素都不动。
                // v1.11.1：大字锚点沿用旧小字（新字号 + 1 Epx）时的两行墨迹块，故测试同样按旧小字高算居中线。
                let legacy_next_font = px_from_epx(crate::units::epx_from_px(next_font, dpi) + 1, dpi);
                let baseline_next_ink = (legacy_next_font - 1).max(1);
                let block = cur_ink + px_from_epx(LYRIC_ROW_INK_GAP_EPX, dpi) + baseline_next_ink;
                let want_top = (cross_len - block) / 2;
                let cur_outer_offset = match edge {
                    TaskbarEdge::Bottom => cur_ink_top,
                    TaskbarEdge::Top => cross_len - (cur_ink_top + cur_ink),
                    _ => unreachable!(),
                };
                assert!(
                    cur_outer_offset == want_top,
                    "{edge:?}@{dpi}: 大字保持居中推导位置 {want_top}，实际 {cur_outer_offset}"
                );

                // (2) v1.11.1：小字从旧 2 Epx 墨迹间隙里借 1 Epx 向大字方向提上去 → 实际间隙 1 Epx；
                // 大字不动，小字严格更靠近大字、且仍不压字（间隙 ≥ 1px）。
                let lift = px_from_epx(LYRIC_ROW_NEXT_LIFT_EPX, dpi);
                let gap_big_small = if edge == TaskbarEdge::Bottom {
                    next_ink_top - (cur_ink_top + cur_ink)
                } else {
                    cur_ink_top - (next_ink_top + next_ink)
                };
                let want_gap = (px_from_epx(LYRIC_ROW_INK_GAP_EPX, dpi).max(1) - lift).max(1);
                assert_eq!(
                    gap_big_small, want_gap,
                    "{edge:?}@{dpi}: 小字上提 {lift}px 后与大字的墨迹间隙应为 {want_gap}px"
                );
                // 小字绝不能越过大字：Bottom 时小字在大字下方，Top 时小字仍在上方。
                if edge == TaskbarEdge::Bottom {
                    assert!(next_ink_top >= cur_ink_top + cur_ink);
                } else {
                    assert!(next_ink_top + next_ink <= cur_ink_top);
                }

                // (3) 底边距 ≥ 4 Epx（物理边界那侧）。
                let edge_ink_bottom = match edge {
                    TaskbarEdge::Bottom => (next_ink_top + next_ink).max(cur_ink_top + cur_ink),
                    TaskbarEdge::Top => cross_len - cur_ink_top.min(next_ink_top),
                    _ => unreachable!(),
                };
                assert!(
                    cross_len - edge_ink_bottom >= px_from_epx(LYRIC_ROW_SAFE_EPX, dpi),
                    "{edge:?}@{dpi}: 底边距 {} < 4 Epx",
                    cross_len - edge_ink_bottom
                );

                // (4) 不溢出
                let lo = cur_ink_top.min(next_ink_top);
                let hi = (cur_ink_top + cur_ink).max(next_ink_top + next_ink);
                assert!(lo >= 0, "{edge:?}@{dpi}: 顶端 {lo} 溢出");
                assert!(hi <= cross_len, "{edge:?}@{dpi}: 底端 {hi} 溢出 {cross_len}");
            }
        }
        // 96dpi、v1.11.1 默认字号 19/16（墨迹 18/15）、无错开：
        // 大字仍在 6..24；小字按旧中心推导后上提 1px → 25..40，墨迹间隙 1px。
        let zero_shift = crate::config::LyricsSpacingConfig {
            next_line_offset_epx: 0,
            ..crate::config::LyricsSpacingConfig::default()
        };
        let out = compute_layout(&LayoutInput {
            spacing: zero_shift,
            ..input(TaskbarEdge::Bottom, 96)
        });
        assert_eq!((out.lyrics_cur.y, out.lyrics_cur.h), (6, 19));
        assert_eq!((out.lyrics_next.y, out.lyrics_next.h), (25, 16));
        let out = compute_layout(&LayoutInput {
            spacing: zero_shift,
            ..input(TaskbarEdge::Top, 96)
        });
        assert_eq!((out.lyrics_cur.y, out.lyrics_cur.h), (24, 19));
        assert_eq!((out.lyrics_next.y, out.lyrics_next.h), (8, 16));
        // 用户实测字号 21/19 于 v1.11.1 改为 21/18（差值恒 3）：
        // 大字槽仍在 4..24；小字 18px 高，上提 1px 后 Bottom 槽 y=25..42，Top y=6..24。
        let rich96 = |edge| {
            compute_layout(&LayoutInput {
                lyric_cur_epx: 21,
                lyric_next_epx: 18,
                edge,
                dpi: 96,
                host_len_px: 480,
                host_thickness_px: 48,
                spacing: zero_shift,
                ..LayoutInput::default()
            })
        };
        let out = rich96(TaskbarEdge::Bottom);
        assert_eq!((out.lyrics_cur.y, out.lyrics_cur.h), (4, 21));
        assert_eq!((out.lyrics_next.y, out.lyrics_next.h), (25, 18));
        let out = rich96(TaskbarEdge::Top);
        assert_eq!((out.lyrics_cur.y, out.lyrics_cur.h), (24, 21));
        assert_eq!((out.lyrics_next.y, out.lyrics_next.h), (6, 18));
    }

    /// 交叉轴带宽 = 字号（v0.3 的核心结论），且当前行不得比下一行窄。
    #[test]
    fn cross_band_equals_font_size() {
        for edge in TaskbarEdge::ALL {
            let horiz = edge.orientation() == Orientation::Horizontal;
            for dpi in [96u32, 120, 144, 192] {
                // 刻意用**非默认**字号（默认+1）：如果实现写死默认常量
                // （`LYRIC_CUR_EPX` 而不是 `input.lyric_cur_epx`），带宽就不会跟着变，
                // 这条测试就红 —— 这才测得出「字号真的接到了带宽」。
                // 选 +1 而不是区间上限：上限在高 dpi 下会让下一行带宽被边界夹掉 1px，
                // 等式就不成立了（布局的硬约束，与字号接线无关）。
                let mut inp = input(edge, dpi);
                inp.lyric_cur_epx = LYRIC_CUR_EPX_DEFAULT as i32 + 1; // 20
                inp.lyric_next_epx = LYRIC_CUR_EPX_DEFAULT as i32 - 1; // 18
                let out = compute_layout(&inp);
                let (cur, next) = if horiz {
                    (out.lyrics_cur.h, out.lyrics_next.h)
                } else {
                    (out.lyrics_cur.w, out.lyrics_next.w)
                };
                // A-6：带宽必须等于**输入给的字号**，而不是等于某个写死的常量。
                assert_eq!(
                    cur,
                    px_from_epx(inp.lyric_cur_epx, dpi),
                    "{edge:?}@{dpi}: 当前行带宽 ≠ 字号"
                );
                assert_eq!(
                    next,
                    px_from_epx(inp.lyric_next_epx, dpi),
                    "{edge:?}@{dpi}: 下一行带宽 ≠ 字号"
                );
                assert!(cur > next, "{edge:?}@{dpi}: 当前行带宽必须大于下一行（AC-5.3）");
            }
        }
    }

    // ---------- AC-6.3 镜像 ----------

    /// AC-6.3：顶部任务栏时各处与底部呈上下镜像（Y 翻转）。
    #[test]
    fn top_is_vertical_mirror_of_bottom() {
        for dpi in [96u32, 120, 144, 192] {
            let inp_b = input(TaskbarEdge::Bottom, dpi);
            let b = compute_layout(&inp_b);
            let t = compute_layout(&input(TaskbarEdge::Top, dpi));
            let h = inp_b.host_thickness_px;
            let mirror = |r: Rect| Rect::from_xywh(r.x, h - r.bottom(), r.w, r.h);

            // 主轴位置完全一致（封面与频谱都从起点开始、长度不变）
            assert_eq!(b.cover.x, t.cover.x, "dpi={dpi}: 封面主轴位置不一致");
            assert_eq!(b.spectrum.x, t.spectrum.x, "dpi={dpi}: 频谱主轴位置不一致");
            // 交叉轴镜像
            assert_eq!(mirror(b.cover), t.cover, "dpi={dpi}: 封面未镜像");
            assert_eq!(mirror(b.spectrum), t.spectrum, "dpi={dpi}: 频谱未镜像");
            // 批次 6：横排按**墨迹**镜像（墨迹占行盒顶部 font−1 行；行盒多出的 1 行留在底侧）。
            let ink_mirror = |r: Rect| {
                let font = r.h;
                let ink = (font - 1).max(1);
                Rect::from_xywh(r.x, h - (r.y + ink), r.w, r.h)
            };
            assert_eq!(
                ink_mirror(b.lyrics_cur).y,
                t.lyrics_cur.y,
                "dpi={dpi}: 当前行墨迹未镜像"
            );
            assert_eq!(
                ink_mirror(b.lyrics_next).y,
                t.lyrics_next.y,
                "dpi={dpi}: 下一行墨迹未镜像"
            );

            // 歌词下一行必须落在「贴近物理边界」的那半侧
            assert!(b.lyrics_next.y > b.lyrics_cur.y, "dpi={dpi}: 底部 next 应在下");
            assert!(t.lyrics_next.y < t.lyrics_cur.y, "dpi={dpi}: 顶部 next 应在上");
        }
    }

    /// 左右任务栏必须互为水平镜像。
    #[test]
    fn left_and_right_are_horizontal_mirrors() {
        let inp_l = input(TaskbarEdge::Left, BASE_DPI);
        let l = compute_layout(&inp_l);
        let r = compute_layout(&input(TaskbarEdge::Right, BASE_DPI));
        assert_eq!(l.cover.y, r.cover.y);
        assert_eq!(l.cover.x, 0);
        assert_eq!(r.cover.x, 0);
        // 歌词：left 的 next 在左（外侧），right 的 next 在右
        assert!(l.lyrics_next.x < l.lyrics_cur.x);
        assert!(r.lyrics_next.x > r.lyrics_cur.x);
    }

    // ---------- §5.3 旋转 ----------

    #[test]
    fn rotation_degrees_are_pinned() {
        assert_eq!(compute_layout(&input(TaskbarEdge::Bottom, 96)).rotation_deg, 0);
        assert_eq!(compute_layout(&input(TaskbarEdge::Top, 96)).rotation_deg, 0);
        assert_eq!(compute_layout(&input(TaskbarEdge::Left, 96)).rotation_deg, 90);
        assert_eq!(compute_layout(&input(TaskbarEdge::Right, 96)).rotation_deg, -90);
        assert_eq!(compute_layout(&input(TaskbarEdge::Left, 96)).rotation(), Rotation::Cw90);
    }

    // ---------- AC-5.6 剩余空间在末端 ----------

    /// AC-5.6：歌词紧贴频谱（B1' 后间距为 0），剩余空白留在 host 末端。
    #[test]
    fn lyrics_adjacent_to_spectrum_with_tail_space() {
        for edge in TaskbarEdge::ALL {
            let inp = input(edge, BASE_DPI);
            let out = compute_layout(&inp);
            let horiz = edge.orientation() == Orientation::Horizontal;
            let (_, s_end) = main_span(horiz, out.spectrum);
            let (l0, l1) = main_span(horiz, out.lyrics_cur);
            assert_eq!(l0, s_end, "{edge:?}: B1' 后歌词必须紧贴频谱末端（间距 0）");
            // 剩余空白仍在 host 末端：歌词末端贴齐 host 末端，
            // 而歌词区长度 = host − 146，内容短的话尾部留白由渲染侧处理。
            assert_eq!(l1, inp.host_len_px, "{edge:?}: 歌词区末端必须贴齐 host 末端");
        }
    }

    /// 歌词不可见时：歌词矩形为空、**间距也归零**，频谱末端就是主轴末端。
    ///
    /// 这条钉住的是「最后一个间距只在歌词可见时存在」。若某天有人写成无条件加，
    /// 歌词隐藏时主轴末端会多出 2 Px 空隙 —— 肉眼看不出来，但会让
    /// `ideal_main_len_px > main_len` 的判定在 146 档上正好翻转（见 LayoutReport 的注释）。
    #[test]
    fn lyrics_hidden_leaves_no_gap_at_the_end() {
        for edge in TaskbarEdge::ALL {
            for dpi in [96u32, 120, 144, 192] {
                let inp = LayoutInput {
                    lyric_cur_epx: LYRIC_CUR_EPX,
                    lyric_next_epx: LYRIC_NEXT_EPX,
                    lyrics_visible: false,
                    ..input(edge, dpi)
                };
                let out = compute_layout(&inp);
                assert!(out.lyrics_cur.is_empty());
                assert!(out.lyrics_next.is_empty());
                assert!(!out.spectrum.is_empty());
                let horiz = edge.orientation() == Orientation::Horizontal;
                let (_, s_end) = main_span(horiz, out.spectrum);
                // 歌词隐藏时**不占**那 2 Epx 间距 ⇒ 如果 host 正好是 146 档，
                // 频谱末端必须贴齐 host 末端。非 146 的 host 上，后面空着是对的
                // （档位表保证不会有 146..244 之间的长度，但本测试用满 480 的 host）。
                if inp.host_len_px <= 146 {
                    assert_eq!(
                        s_end, inp.host_len_px,
                        "{edge:?}@{dpi}: 146 档歌词隐藏后频谱末端 {s_end} 应贴齐 host 末端 {}",
                        inp.host_len_px
                    );
                } else {
                    // 更长 host 上：频谱末端之后到 host 末端不该再有任何矩形
                    let lyrics_start = if horiz { out.lyrics_cur.x } else { out.lyrics_cur.y };
                    assert_eq!(lyrics_start, 0, "{edge:?}@{dpi}: 歌词隐藏时歌词矩形必须为空");
                    assert!(s_end <= inp.host_len_px, "{edge:?}@{dpi}: 频谱越界");
                }
            }
        }
    }

    // ---------- AC-8.3 降级 ----------

    /// AC-8.3：间隙不足时压缩，且绝不越界、绝不 panic。
    #[test]
    fn tight_host_degrades_without_overflow() {
        for len in [1, 2, 8, 16, 40, 60, 90, 120, 146, 200, 300, 400] {
            for edge in TaskbarEdge::ALL {
                let inp = LayoutInput {
                    lyric_cur_epx: LYRIC_CUR_EPX,
                    lyric_next_epx: LYRIC_NEXT_EPX,
                    host_len_px: len,
                    ..input(edge, BASE_DPI)
                };
                let (out, rep) = compute_layout_with_report(&inp);
                let bounds = host_bounds(&inp);
                for (name, r) in all_rects(&out) {
                    assert!(r.is_within(&bounds), "{edge:?} len={len}: {name}={r:?} 越界 {bounds:?}");
                }
                // 146 = 48 + 2 + 96 是「三段都放得下」的边界；短于它必然降级。
                if len < 146 {
                    assert!(rep.degraded, "{edge:?} len={len} 应报降级");
                }
            }
        }
    }

    /// 正常尺寸不应报降级。
    #[test]
    fn normal_size_is_not_degraded() {
        for edge in TaskbarEdge::ALL {
            for dpi in [96u32, 120, 144, 192] {
                let (_, rep) = compute_layout_with_report(&input(edge, dpi));
                assert!(!rep.degraded, "{edge:?}@{dpi} 不该降级: {rep:?}");
            }
        }
    }

    /// **146 档正好卡在 `ideal_main_len_px > main_len` 的边界上**。
    ///
    /// 这条守着一个反直觉的事实：`degraded` 里的 `ideal_main_len_px > main_len`
    /// 这一项**不是恒真项**，而是「档位表越界」的守门员。
    ///
    /// - 歌词可见（默认间距，`spectrum_lyrics_gap = 0`）：`ideal = 48 + 2 + 96 = 146`
    ///   ⇒ `146 > 146` 为假，但 `lyrics_clamped` 为真（歌词让到 0）
    /// - 歌词隐藏：`lyrics_gap = 0` ⇒ `fixed = 50`，`ideal = 146` ⇒ `146 > 146` 为**假**
    ///
    /// 所以 146 档（歌词已隐藏）恰好**不**触发这一项。删掉它就没有任何东西会
    /// 报「host 比档位表还短」了 —— 我一开始怀疑它是恒真、准备删掉，
    /// 实算之后发现 146 正好卡在边界上。
    #[test]
    fn degradation_boundary_is_exactly_146() {
        // 146 档、歌词隐藏 ⇒ 不该因为「理想长度 > 实际长度」而降级
        let inp = LayoutInput {
            lyric_cur_epx: LYRIC_CUR_EPX,
            lyric_next_epx: LYRIC_NEXT_EPX,
            host_len_px: 146,
            lyrics_visible: false,
            ..input(TaskbarEdge::Bottom, BASE_DPI)
        };
        let (out, rep) = compute_layout_with_report(&inp);
        assert_eq!(out.spectrum.w, 96);
        assert!(!rep.spectrum_clamped, "146 档频谱不该被压");
        assert!(!rep.degraded, "146 档（歌词隐藏）不该降级: {rep:?}");
        assert_eq!(rep.ideal_main_len_px, 146, "歌词隐藏时理想长度正好是 146");

        // 145 就真降级了
        let inp145 = LayoutInput {
            lyric_cur_epx: LYRIC_CUR_EPX,
            lyric_next_epx: LYRIC_NEXT_EPX,
            host_len_px: 145,
            lyrics_visible: false,
            ..input(TaskbarEdge::Bottom, BASE_DPI)
        };
        let (_, rep145) = compute_layout_with_report(&inp145);
        assert!(rep145.degraded, "145 档应降级");

        // 歌词可见、host 正好 146：频谱必须**先保住 96**，歌词让到 0。
        //
        // 这是「频谱先保、歌词先让」这条优先级的判据。146 = 48 + 2 + 96，
        // 歌词那个间距被一起收回，所以频谱能完整保住 96；
        // 如果实现成「先扣歌词间距再看频谱」，这里会得到 94 —— 正是曾经的写法。
        let inp146v = LayoutInput {
            lyric_cur_epx: LYRIC_CUR_EPX,
            lyric_next_epx: LYRIC_NEXT_EPX,
            host_len_px: 146,
            lyrics_visible: true,
            ..input(TaskbarEdge::Bottom, BASE_DPI)
        };
        let (out146v, rep146v) = compute_layout_with_report(&inp146v);
        assert_eq!(out146v.spectrum.w, 96, "频谱先保 96（不是 94）");
        assert_eq!(out146v.lyrics_cur.w, 0, "歌词让到 0");
        assert!(rep146v.lyrics_clamped);
        assert!(!rep146v.spectrum_clamped, "146 档频谱不该被压");
    }

    /// `ideal_main_len_px` 必须与 `fixed_with_lyrics` / `lyrics_main` 同口径，
    /// 把非零的「频谱-歌词」间距算进去（AC-8.3 诊断日志）。
    #[test]
    fn ideal_main_len_includes_spectrum_lyrics_gap_when_lyrics_visible() {
        use crate::config::{LyricSpacingPreset, LyricsSpacingConfig};
        for gap_epx in [0u8, 3, 8] {
            let inp = LayoutInput {
                spacing: LyricsSpacingConfig {
                    preset: LyricSpacingPreset::Rich,
                    spectrum_lyrics_gap_epx: gap_epx,
                    ..LyricsSpacingConfig::default()
                },
                ..input(TaskbarEdge::Bottom, BASE_DPI)
            };
            let (out, rep) = compute_layout_with_report(&inp);
            let gap_px = px_from_epx(i32::from(inp.spacing.effective_spectrum_lyrics_gap_epx()), BASE_DPI);
            let cover_gap = px_from_epx(i32::from(inp.spacing.effective_cover_spectrum_gap_epx()), BASE_DPI);
            assert_eq!(out.lyrics_cur.x - out.spectrum.right(), gap_px);
            assert_eq!(rep.ideal_main_len_px, 48 + cover_gap + gap_px + 96);
            assert_eq!(rep.degraded, rep.ideal_main_len_px > inp.host_len_px);
        }
    }

    /// 退化输入（0 或负尺寸）必须安全返回空布局，不 panic。
    #[test]
    fn non_positive_host_is_safe() {
        for (l, t) in [(0, 48), (48, 0), (-10, 48), (48, -10), (0, 0)] {
            let inp = LayoutInput {
                lyric_cur_epx: LYRIC_CUR_EPX,
                lyric_next_epx: LYRIC_NEXT_EPX,
                host_len_px: l,
                host_thickness_px: t,
                ..LayoutInput::default()
            };
            let out = compute_layout(&inp);
            for (_, r) in all_rects(&out) {
                assert!(r.is_empty(), "({l},{t}) 应全空");
            }
        }
    }

    // ---------- 字号 ----------

    /// 歌词字号折算后恒为 19 / 16 Epx（v1.11.1：小字小 3 号），且当前行严格更大。
    #[test]
    fn lyric_font_is_19_16_epx() {
        for dpi in [96u32, 120, 144, 192] {
            let (cur, next) = lyric_font_px(dpi);
            assert_eq!(crate::units::epx_from_px(cur, dpi), LYRIC_CUR_EPX, "dpi={dpi}");
            assert_eq!(crate::units::epx_from_px(next, dpi), LYRIC_NEXT_EPX, "dpi={dpi}");
            assert!(cur > next, "dpi={dpi}: 当前行字号必须大于下一行（AC-5.3）");
        }
        // 96 dpi 的具体数字（v0.4：14/12 → 18/16 → P1-3 19/17 → v1.11.1 19/16）
        assert_eq!(lyric_font_px(96), (19, 16));
        assert_eq!(lyric_font_px(144), (29, 24));
    }

    // ---------- AC-8.3 性能 ----------

    /// AC-NF6.1：同样的输入必须产出同样的输出（无全局状态、无隐藏可变性）。
    #[test]
    fn compute_layout_is_deterministic() {
        let inp = input(TaskbarEdge::Left, 144);
        let first = compute_layout(&inp);
        for _ in 0..32 {
            assert_eq!(compute_layout(&inp), first);
        }
    }

    // ---------- 批次 4a：组件间距 ----------

    fn spacing_layout(edge: TaskbarEdge, dpi: u32, spacing: crate::config::LyricsSpacingConfig) -> LayoutOutput {
        let mut inp = input(edge, dpi);
        inp.spacing = spacing;
        compute_layout(&inp)
    }

    /// 三档间距必须真实改变封面 / 频谱 / 歌词的间隙，且均衡档 = 旧几何。
    #[test]
    fn batch4_spacing_presets_move_components_and_keep_layout_valid() {
        use crate::config::{LyricSpacingPreset, LyricsSpacingConfig};

        // 默认档（均衡 + 微调 2/0）下 96dpi 的旧几何：封面 0..48，频谱 50..146，歌词 146 起。
        let base = spacing_layout(TaskbarEdge::Bottom, BASE_DPI, LyricsSpacingConfig::default());
        assert_eq!((base.cover.x, base.cover.w), (0, 48));
        assert_eq!((base.spectrum.x, base.spectrum.w), (50, 96));
        assert_eq!(base.lyrics_cur.x, 146, "均衡档必须保持旧歌词起点 146");

        let mut prev_spectrum_start = -1;
        let mut prev_lyrics_start = -1;
        for preset in LyricSpacingPreset::ALL {
            let spacing = LyricsSpacingConfig {
                preset,
                ..LyricsSpacingConfig::default()
            };
            for edge in TaskbarEdge::ALL {
                for dpi in [96u32, 120, 144, 192] {
                    let inp = LayoutInput {
                        spacing,
                        ..input(edge, dpi)
                    };
                    let (out, report) = compute_layout_with_report(&inp);
                    let bounds = host_bounds(&inp);
                    for (name, r) in all_rects(&out) {
                        assert!(!r.is_empty(), "{preset:?} {edge:?}@{dpi}: {name} 为空");
                        assert!(r.is_within(&bounds), "{preset:?} {edge:?}@{dpi}: {name} 越界");
                    }
                    let horiz = edge.orientation() == Orientation::Horizontal;
                    let (s0, s1) = main_span(horiz, out.spectrum);
                    let (c0, c1) = main_span(horiz, out.cover);
                    let (l0, l1) = main_span(horiz, out.lyrics_cur);
                    assert_eq!(c0, 0, "{preset:?} {edge:?}@{dpi}: 封面贴物理起点");
                    assert_eq!(
                        c1 - c0,
                        px_from_epx(48, dpi),
                        "{preset:?} {edge:?}@{dpi}: 封面边长 = host 短边"
                    );
                    let gap = px_from_epx(i32::from(spacing.effective_cover_spectrum_gap_epx()), dpi);
                    let sg = px_from_epx(i32::from(spacing.effective_spectrum_lyrics_gap_epx()), dpi);
                    assert_eq!(s0 - c1, gap, "{preset:?} {edge:?}@{dpi}: 封面-频谱间隙");
                    assert_eq!(l0 - s1, sg, "{preset:?} {edge:?}@{dpi}: 频谱-歌词间隙");
                    // 歌词槽一直吃到 host 末端：改间隙只是把可用长度让给歌词。
                    assert_eq!(l1, inp.host_len_px, "{preset:?} {edge:?}@{dpi}: 歌词应占满剩余主轴");
                    assert!(!report.spectrum_clamped, "{preset:?} {edge:?}@{dpi}: 频谱不该被压");
                    assert!(!report.lyrics_clamped, "{preset:?} {edge:?}@{dpi}: 歌词不该被压到 0");
                }
            }
            let out = spacing_layout(TaskbarEdge::Bottom, BASE_DPI, spacing);
            let s0 = out.spectrum.x;
            let l0 = out.lyrics_cur.x;
            assert!(
                s0 > prev_spectrum_start && l0 > prev_lyrics_start,
                "{preset:?}: 档位应从紧凑到丰富单调把组件往后推（频谱 {s0}，歌词 {l0}）"
            );
            prev_spectrum_start = s0;
            prev_lyrics_start = l0;
        }
        // 具体值：紧凑 1/0 → 频谱 49、歌词 145；均衡 2/0 → 50 / 146；丰富 4/2 → 52 / 150。
        let compact = spacing_layout(
            TaskbarEdge::Bottom,
            BASE_DPI,
            LyricsSpacingConfig {
                preset: LyricSpacingPreset::Compact,
                ..LyricsSpacingConfig::default()
            },
        );
        assert_eq!((compact.spectrum.x, compact.lyrics_cur.x), (49, 145));
        let rich = spacing_layout(
            TaskbarEdge::Bottom,
            BASE_DPI,
            LyricsSpacingConfig {
                preset: LyricSpacingPreset::Rich,
                ..LyricsSpacingConfig::default()
            },
        );
        assert_eq!((rich.spectrum.x, rich.lyrics_cur.x), (52, 150));
    }

    /// 固定歌词框宽度：只收窄、不放大；太窄的 host 仍要安全降级；四向一致。
    #[test]
    fn batch4_fixed_lyric_box_width_narrows_only_and_never_overflows() {
        use crate::config::{LyricSpacingPreset, LyricsSpacingConfig};

        for edge in TaskbarEdge::ALL {
            for dpi in [96u32, 120, 144] {
                let base = input(edge, dpi);
                let horiz = edge.orientation() == Orientation::Horizontal;
                let auto = spacing_layout(edge, dpi, LyricsSpacingConfig::default());
                let auto_len = main_span(horiz, auto.lyrics_cur).1 - main_span(horiz, auto.lyrics_cur).0;
                assert_eq!(
                    auto_len,
                    base.host_len_px - px_from_epx(48 + 2 + 96, dpi),
                    "自动宽度应吃掉全部剩余"
                );

                for epx in [96u16, 120, 180, 320] {
                    let spacing = LyricsSpacingConfig {
                        lyric_box_width_epx: epx,
                        ..LyricsSpacingConfig::default()
                    };
                    let inp = LayoutInput {
                        spacing,
                        ..input(edge, dpi)
                    };
                    let (out, report) = compute_layout_with_report(&inp);
                    let bounds = host_bounds(&inp);
                    let want = px_from_epx(i32::from(epx), dpi).min(auto_len);
                    let (l0, l1) = main_span(horiz, out.lyrics_cur);
                    assert_eq!(l1 - l0, want, "{edge:?}@{dpi}: 框宽 {epx} Epx 应收窄到 {want}");
                    assert_eq!(
                        main_span(horiz, out.lyrics_next).1 - main_span(horiz, out.lyrics_next).0,
                        want
                    );
                    assert!(out.lyrics_cur.is_within(&bounds), "{edge:?}@{dpi}: 固定框不能越界");
                    assert!(out.lyrics_next.is_within(&bounds));
                    assert!(!report.spectrum_clamped);
                    assert!(!report.lyrics_clamped);
                    // 频谱 / 封面 / 歌词起点不因框宽改变。
                    assert_eq!(main_span(horiz, out.spectrum), main_span(horiz, auto.spectrum));
                    assert_eq!(main_span(horiz, out.lyrics_cur).0, main_span(horiz, auto.lyrics_cur).0);
                }

                // 框比可用槽宽还大：绝不放大；固定 320 遇到窄槽时等于自动。
                let narrow = LayoutInput {
                    host_len_px: px_from_epx(300, dpi),
                    spacing: LyricsSpacingConfig {
                        lyric_box_width_epx: 320,
                        ..LyricsSpacingConfig::default()
                    },
                    ..input(edge, dpi)
                };
                let (out, _) = compute_layout_with_report(&narrow);
                let avail = narrow.host_len_px - px_from_epx(48 + 2 + 96, dpi);
                assert_eq!(
                    main_span(horiz, out.lyrics_cur).1 - main_span(horiz, out.lyrics_cur).0,
                    avail,
                    "{edge:?}@{dpi}: 固定框不能大于可用槽宽"
                );
                assert!(out.lyrics_cur.is_within(&host_bounds(&narrow)));
            }
        }

        // 丰富档的间隙更多，自动歌词槽相应更短：框宽取 min。
        let rich_auto = spacing_layout(
            TaskbarEdge::Bottom,
            BASE_DPI,
            LyricsSpacingConfig {
                preset: LyricSpacingPreset::Rich,
                ..LyricsSpacingConfig::default()
            },
        );
        assert_eq!(rich_auto.lyrics_cur.w, 480 - 48 - 4 - 96 - 2);
        let rich_box = spacing_layout(
            TaskbarEdge::Bottom,
            BASE_DPI,
            LyricsSpacingConfig {
                preset: LyricSpacingPreset::Rich,
                lyric_box_width_epx: 320,
                ..LyricsSpacingConfig::default()
            },
        );
        assert_eq!(rich_box.lyrics_cur.w, 320, "320 < 330 才按固定宽度");
    }

    /// 竖排：列间距（当前行 / 下一行的交叉轴间隙）与下一行错开量跟随同一档位，且不越界。
    #[test]
    fn batch4_vertical_column_gap_and_next_line_offset_follow_spacing() {
        use crate::config::{LyricSpacingPreset, LyricsSpacingConfig};

        for edge in [TaskbarEdge::Left, TaskbarEdge::Right] {
            for (preset, want_col) in [
                (LyricSpacingPreset::Compact, 3),
                (LyricSpacingPreset::Balanced, 4),
                (LyricSpacingPreset::Rich, 6),
            ] {
                for shift_epx in [0u8, 2, 4, 8] {
                    let inp = LayoutInput {
                        spacing: LyricsSpacingConfig {
                            preset,
                            next_line_offset_epx: shift_epx,
                            ..LyricsSpacingConfig::default()
                        },
                        ..input(edge, BASE_DPI)
                    };
                    let out = compute_layout(&inp);
                    let bounds = host_bounds(&inp);
                    assert!(out.lyrics_cur.is_within(&bounds));
                    assert!(out.lyrics_next.is_within(&bounds));
                    // 字号带宽不随间距档位改变（间距只调间距本身）。
                    assert_eq!(out.lyrics_cur.w, 19, "当前行带宽应保持字号宽");
                    assert_eq!(out.lyrics_next.w, 16, "下一行带宽应保持字号宽（v1.11.1 差值恒 3 → 16）");
                    // v2.1 §3.1 竖排外安全优先公式：
                    // safe_outer=4、safe_inner=2；剩余 48−4−16−19−2=7，col_gap_eff=min(col_gap+shift, 7)。
                    let gap = if edge == TaskbarEdge::Right {
                        out.lyrics_next.x - out.lyrics_cur.right()
                    } else {
                        out.lyrics_cur.x - out.lyrics_next.right()
                    };
                    let cap = 48 - 4 - 16 - 19 - 2; // 7
                    let want_gap = (want_col + i32::from(shift_epx)).min(cap).max(2.min(cap));
                    assert_eq!(
                        gap, want_gap,
                        "{edge:?} {preset:?} shift {shift_epx}（外安全优先，上限 {cap}）"
                    );
                    // 外侧安全距：Left 的 next 恒从 x=4 起（Right 镜像到 26）。
                    if edge == TaskbarEdge::Left {
                        assert_eq!(out.lyrics_next.x, 4, "Left 外侧安全距 4 Epx");
                    } else {
                        assert_eq!(out.lyrics_next.right(), 44, "Right 外侧安全距 4 Epx");
                    }
                    // 越靠边的一行是 next：Right 时 next 更靠右，Left 时 next 更靠左。
                    if edge == TaskbarEdge::Right {
                        assert!(out.lyrics_next.x > out.lyrics_cur.x);
                    } else {
                        assert!(out.lyrics_next.x < out.lyrics_cur.x);
                    }
                    // 下一行不会被推出 host 之外；错开量到上限会被可用空间截住。
                    assert!(out.lyrics_next.right() <= bounds.right() && out.lyrics_next.x >= 0);
                }
            }
        }
        // 横排（批次 6）：下一行错开量朝物理边界推 next，但底边距 ≥ 4 Epx 是硬约束。
        // 96dpi 默认字号下墨迹块恰好占满 4..44，错开量被安全边距截为 0；144dpi 有余量，真实生效。
        // v1.11.1 默认字号 19/16（墨迹 18/15）：大字锚点不动（顶 6），小字按旧块居中后上提 1 → 25；
        // 错开 4 Epx 时 25+4=29，被底距 ≥4（max_next_top=29）截住。
        let bottom = LayoutInput {
            spacing: LyricsSpacingConfig {
                next_line_offset_epx: 4,
                ..LyricsSpacingConfig::default()
            },
            ..input(TaskbarEdge::Bottom, BASE_DPI)
        };
        let out = compute_layout(&bottom);
        assert_eq!(out.lyrics_cur.y, 6, "96dpi 当前行墨迹顶固定 6");
        assert_eq!(out.lyrics_next.y, 29, "96dpi 错开量被底边距截住，next 槽顶 29");
        assert!(out.lyrics_next.is_within(&host_bounds(&bottom)));
        let top = LayoutInput {
            edge: TaskbarEdge::Top,
            ..bottom
        };
        let out_top = compute_layout(&top);
        assert_eq!(out_top.lyrics_cur.y, 24, "Top 应镜像当前行墨迹");
        assert_eq!(out_top.lyrics_next.y, 4, "Top 时 next 墨迹顶 4（底边距 4 截住）");

        // 144dpi（19/16 → 29/24 Px，墨迹 28/23）：大字锚点 8 不动；0 错开 → 小字 37（上提 2px）；
        // 错开 4 Epx=6px 被底距 6px 截到 43（43+23=66，距 72 留 6px）。
        let d144 = |shift: u8| {
            compute_layout(&LayoutInput {
                spacing: LyricsSpacingConfig {
                    next_line_offset_epx: shift,
                    ..LyricsSpacingConfig::default()
                },
                ..input(TaskbarEdge::Bottom, 144)
            })
        };
        let base144 = d144(0);
        assert_eq!((base144.lyrics_cur.y, base144.lyrics_next.y), (8, 37));
        let shifted144 = d144(4);
        assert_eq!(shifted144.lyrics_cur.y, 8, "错开只动 next，当前行不动");
        assert_eq!(
            shifted144.lyrics_next.y, 43,
            "144dpi 错开生效并被底距 6 Px 截住：37 → 43"
        );
    }

    // ---------- v2.1 §3.1 竖排两列「外安全优先」确定性游标 ----------

    fn rich_input(edge: TaskbarEdge, dpi: u32, cur_epx: i32, next_epx: i32, shift: u8) -> LayoutInput {
        use crate::config::{LyricSpacingPreset, LyricsSpacingConfig};
        LayoutInput {
            lyric_cur_epx: cur_epx,
            lyric_next_epx: next_epx,
            spacing: LyricsSpacingConfig {
                preset: LyricSpacingPreset::Rich,
                next_line_offset_epx: shift,
                ..LyricsSpacingConfig::default()
            },
            ..input(edge, dpi)
        }
    }

    #[test]
    fn vertical_two_columns_safe_outer_formula_matches_spec_at_96dpi() {
        // 基准配置 cur=21 / next=18 @96dpi（rich 档列距 6）：safe_outer 4、gap_eff 3、cur 25..46、内侧余量 2。
        let left = compute_layout(&rich_input(TaskbarEdge::Left, 96, 21, 18, 0));
        assert_eq!((left.lyrics_next.x, left.lyrics_next.right()), (4, 22));
        assert_eq!((left.lyrics_cur.x, left.lyrics_cur.right()), (25, 46));
        assert_eq!(left.lyrics_cur.w, 21);
        assert_eq!(left.lyrics_next.w, 18);

        // Right 严格镜像：cur 2..23，next 26..44。
        let right = compute_layout(&rich_input(TaskbarEdge::Right, 96, 21, 18, 0));
        assert_eq!((right.lyrics_cur.x, right.lyrics_cur.right()), (2, 23));
        assert_eq!((right.lyrics_next.x, right.lyrics_next.right()), (26, 44));
    }

    #[test]
    fn vertical_columns_mirror_left_right_for_all_dpis_and_edges() {
        for dpi in [96u32, 144] {
            let l = compute_layout(&rich_input(TaskbarEdge::Left, dpi, 21, 18, 0));
            let r = compute_layout(&rich_input(TaskbarEdge::Right, dpi, 21, 18, 0));
            let cross = px_from_epx(48, dpi);
            let mirror = |x: Rect| Rect::from_xywh(cross - (x.x + x.w), x.y, x.w, x.h);
            assert_eq!(mirror(l.lyrics_cur), r.lyrics_cur, "dpi={dpi} cur 镜像");
            assert_eq!(mirror(l.lyrics_next), r.lyrics_next, "dpi={dpi} next 镜像");
        }
    }

    #[test]
    fn vertical_large_font_hides_next_and_reports_clamped() {
        // 23 Epx：cur=23 / next=20；safe_outer 4 + next 20 + gap 2 + cur 23 = 49 > 48 → 隐藏 next。
        let inp = rich_input(TaskbarEdge::Left, 96, 23, 20, 0);
        let (out, report) = compute_layout_with_report(&inp);
        assert_eq!(out.lyrics_next, Rect::ZERO, "放不下时 next 应为空矩形");
        assert!(report.lyrics_clamped, "应置 lyrics_clamped=true");
        assert!(report.degraded);
        assert_eq!(out.lyrics_cur.w, 23);
        assert!(out.lyrics_cur.is_within(&host_bounds(&inp)), "cur 永不越界");
    }

    #[test]
    fn vertical_cursor_does_not_depend_on_decoration_toggles() {
        // `compute_layout` 输入不含装饰层开关；同一 LayoutInput 的多次计算必须逐字段相等。
        let inp = rich_input(TaskbarEdge::Left, 96, 21, 18, 0);
        let a = compute_layout(&inp);
        let b = compute_layout(&inp);
        assert_eq!(a, b);
        // 不同字号/间距只改应该改的槽位，不改变宿主边界约束。
        for edge in [TaskbarEdge::Left, TaskbarEdge::Right] {
            for dpi in [96, 144] {
                for cur in 15..=23 {
                    let inp = rich_input(edge, dpi, cur, cur - 3, 0);
                    let (out, report) = compute_layout_with_report(&inp);
                    let bounds = host_bounds(&inp);
                    assert!(out.lyrics_cur.is_within(&bounds), "{edge:?}@{dpi} cur={cur} 越界");
                    if !out.lyrics_next.is_empty() {
                        assert!(out.lyrics_next.is_within(&bounds), "{edge:?}@{dpi} cur={cur} next 越界");
                    } else {
                        assert!(report.lyrics_clamped, "{edge:?}@{dpi} cur={cur} 空 next 必须标记降级");
                    }
                }
            }
        }
    }
}
