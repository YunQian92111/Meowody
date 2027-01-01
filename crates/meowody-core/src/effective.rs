// SPDX-License-Identifier: GPL-3.0-only
//! 单一生效真源 `EffectiveRule`（UI_SPEC v2.1 §2.1 / §3）。
//!
//! 纯函数：零 IO、零 Win32、零时间源；不依赖其它 meowody crate。
//! 给定 `(Config, RenderContext, LayoutOutput)` 计算当前条件下真实生效的歌词/频谱/
//! 可读性保护（自动柔罩）/过渡参数，供原生渲染与设置页诊断共用。

use crate::appearance::{MotionTier, Rgba};
use crate::backdrop::{backdrop_tint, background_base_alpha};
use crate::config::{
    BackgroundMaterial, Config, LyricMotionDuration, LyricSpacingPreset, MediaBarScene, SpectrumColorSource,
};
use crate::geometry::{Orientation, PhysicalEdge, Rect, TaskbarEdge};
use crate::layout::LayoutOutput;
use crate::units::{dpi_or_base, px_from_epx};

/// 柔罩极性（沿用 `BackingPolarity` 名）：由**当前歌词墨色亮度**决定，与 `theme.dark` 解耦。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackingPolarity {
    /// 浅亮歌词（白/暖金/薄荷等）→ 深色柔罩 `rgb(3,6,11)`。
    Dark,
    /// 深色歌词（黑等）→ 浅色柔罩 `rgb(255,255,255)`。
    Light,
}

/// 现场渲染条件（不含时间源；`backdrop_alpha` 等由调用方传入）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RenderContext {
    pub scene: MediaBarScene,
    pub theme_dark: bool,
    pub edge: TaskbarEdge,
    pub dpi: u32,
    pub material: BackgroundMaterial,
    pub has_media: bool,
    /// 当前磨砂背景淡入淡出 level（0..=1）。
    pub backdrop_alpha: f32,
    pub motion_tier: MotionTier,
    pub high_contrast: bool,
    pub reduced_transparency: bool,
    pub playing: bool,
}

impl Default for RenderContext {
    fn default() -> Self {
        Self {
            scene: MediaBarScene::Stillwater,
            theme_dark: true,
            edge: TaskbarEdge::Bottom,
            dpi: 96,
            material: BackgroundMaterial::Transparent,
            has_media: true,
            backdrop_alpha: 0.0,
            motion_tier: MotionTier::Full,
            high_contrast: false,
            reduced_transparency: false,
            playing: false,
        }
    }
}

/// 自动柔罩参数（取代字幕式 Halo 字形副本）。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ScrimSpec {
    /// 柔罩 RGB：亮墨 → `[3,6,11]` 暗罩；暗墨 → `[255,255,255]` 亮罩。
    pub rgb: [u8; 3],
    /// 峰值 alpha（0.0..=0.62）；0 表示不需要罩。
    pub alpha: f32,
    /// 平台区在文字 bbox 外再扩的 Epx（固定 4.0）。
    pub pad_epx: f32,
    /// 平台区外再羽化的 Epx（固定 10.0）。
    pub feather_epx: f32,
}

/// 可读性计划：自动柔罩主保护 + 柔罩极性。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LegibilityPlan {
    /// 局部背景估算色（零读屏）。
    pub bg_est: [u8; 3],
    /// 柔罩极性（跟歌词墨色亮度，不跟主题深浅）。
    pub polarity: BackingPolarity,
    /// 自动柔罩（始终给出；对比已足够时 alpha 为 0）。
    pub scrim: ScrimSpec,
    /// 墨色与 `bg_est` 的 WCAG 对比度。
    pub contrast_on_bg: f32,
    /// 墨色与「`bg_est` 叠柔罩峰值」合成色的 WCAG 对比度（等效外圈保护）。
    pub contrast_with_scrim: f32,
}

/// 换行 / 切歌弹簧过渡的规格常量（与 [`TransitionTiming`] 同处，供 session 与设置页 JSON 共用）。
///
/// v2.6.0 起歌词换句 / 切歌改用弹簧物理（Apple 风格 response + damping；
/// v2.6.1 起位移改为临界阻尼，取消过冲/回弹，直接单调到位）：
/// - 每个时长档位 D（180 / 300 / 480 ms）是**感知时长**（total 收敛目标），
///   弹簧响应 `response_ms = 0.72·D`，阻尼比 `1.0` = 临界阻尼（**无过冲、不回弹**）；
///   单行弹簧在 `settle_ms = 1.25·response_ms = 0.9·D` 时基本收敛（残差 <0.4%）。
/// - 新 L1（当前行）在 `enter_delay_ms = 0.34·D` 后启动；旧 L1 从 0 立即启动，
///   L2（下一行）相对 L1 延迟 `stagger_ms = 0.12·D`（退场 / 入场都错峰）。
/// - 位移幅度：旧行沿离场方向移出 6 Epx（`exit_shift_epx`）；新行自反侧 12 Epx
///   （`enter_shift_epx`）滑回原位；速度连续加速后平滑减速，不越过目标槽。
/// - 整段从过渡起点到新 L2 收敛：`enter_delay_ms + stagger_ms + settle_ms = 1.36·D`。
/// - 方向沿用最终屏幕坐标：横排旧行向上（`-y`）、新行自下方（`+y`）；竖排左任务栏
///   旧行向右（`+x`）、新行自左方（`-x`）；竖排右任务栏旧行向左（`-x`）、新行自右方（`+x`）。
/// - 换句与切歌同效；Reduced 档仍是 100ms 纯 alpha（无位移、无延迟、无错峰）。
pub const HANDOFF_SPRING_RESPONSE_FRACTION: f32 = 0.72;
/// 弹簧阻尼比：1.0 = 临界阻尼（无过冲、不回弹，直接到位）。
pub const HANDOFF_SPRING_DAMPING_RATIO: f32 = 1.0;
/// 单行弹簧收敛时长 / response 的系数（1.25 时残差 < 0.4%）。
pub const HANDOFF_SPRING_SETTLE_FACTOR: f32 = 1.25;
/// 旧行 L1 启动后，L2（下一行）的错峰延迟占 D 的比例。
pub const HANDOFF_STAGGER_FRACTION: f32 = 0.12;
/// 新 L1 入场启动延迟占 D 的比例。
pub const HANDOFF_ENTER_DELAY_FRACTION: f32 = 0.34;
/// 透明度淡入淡出弹簧的响应系数（相对 `response_ms`；临界阻尼，绝不过冲/回闪）。
pub const HANDOFF_ALPHA_RESPONSE_FACTOR: f32 = 0.72;
/// 旧行沿离场方向目标位移（Epx）。
pub const HANDOFF_EXIT_SHIFT_EPX: f32 = 6.0;
/// 新行自反侧入场起点偏移（Epx）。
pub const HANDOFF_ENTER_SHIFT_EPX: f32 = 12.0;

/// 换行 / 切歌弹簧过渡时间线（毫秒 / Epx；换句与切歌共用同一套三档时长 180 / 300 / 480ms）。
///
/// 运动由 [`crate::spring::SpringSpec`]（`response_ms`、`damping_ratio`）解析求解；本结构只承载
/// 「同一套参数下各行的起始时刻与位移幅度」，不包含具体缓动函数：
/// - 旧行：L1 在 `t=0` 从 `from_shift_epx`（通常 0）以初速度开始向 `+exit_shift_epx`
///   弹簧运动并淡出；L2 推迟 `stagger_ms` 同样从自己快照的位移/速度/alpha 出发；
/// - 新行：L1 在 `enter_delay_ms` 后从 `-enter_shift_epx` 以 0 初速弹簧滑向 0；
///   L2 再推迟 `stagger_ms`；位移为临界阻尼、无过冲；透明度单独用 `alpha_spring()`
///   （临界阻尼、无过冲/回闪）并在 `alpha_settle_ms()` 后精确取 1/0；
/// - `settle_ms` 是单行弹簧收敛时长；整段到新 L2 收敛的 `total_ms = enter_delay_ms +
///   stagger_ms + settle_ms`。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransitionTiming {
    /// 弹簧感知响应时长（毫秒，= 0.72·D）。
    pub response_ms: f32,
    /// 弹簧阻尼比（1.0 = 临界阻尼，无过冲/不回弹）。
    pub damping_ratio: f32,
    /// 单行弹簧收敛时长（毫秒，= response_ms × 1.25 = 0.9·D）。
    pub settle_ms: f32,
    /// 新 L1（当前行）入场启动延迟（= 0.34·D）。
    pub enter_delay_ms: f32,
    /// L2（下一行）相对 L1 的错峰延迟（= 0.12·D；退场 / 入场共用）。
    pub stagger_ms: f32,
    /// 旧行沿离场方向的目标位移（Epx，6.0）。
    pub exit_shift_epx: f32,
    /// 新行自反侧入场的起始偏移（Epx，12.0）。
    pub enter_shift_epx: f32,
}

impl TransitionTiming {
    /// 由档位感知时长 D（现行档位 180 / 300 / 480 ms）派生整条弹簧过渡时间线。
    pub fn from_total_ms(total_ms: f32) -> Self {
        let d = if total_ms.is_finite() && total_ms > 0.0 {
            total_ms
        } else {
            0.0
        };
        let response_ms = d * HANDOFF_SPRING_RESPONSE_FRACTION;
        Self {
            response_ms,
            damping_ratio: HANDOFF_SPRING_DAMPING_RATIO,
            settle_ms: response_ms * HANDOFF_SPRING_SETTLE_FACTOR,
            enter_delay_ms: d * HANDOFF_ENTER_DELAY_FRACTION,
            stagger_ms: d * HANDOFF_STAGGER_FRACTION,
            exit_shift_epx: HANDOFF_EXIT_SHIFT_EPX,
            enter_shift_epx: HANDOFF_ENTER_SHIFT_EPX,
        }
    }

    /// 对应的弹簧模型（response_ms + damping_ratio）。
    pub fn spring(&self) -> crate::spring::SpringSpec {
        crate::spring::SpringSpec::new(self.response_ms, self.damping_ratio)
    }

    /// 透明度专用弹簧：临界阻尼（`damping_ratio = 1.0`，无过冲/回闪），响应为
    /// `response_ms × HANDOFF_ALPHA_RESPONSE_FACTOR`；与位移一样单调趋近、不回弹。
    pub fn alpha_spring(&self) -> crate::spring::SpringSpec {
        crate::spring::SpringSpec::new(self.response_ms * HANDOFF_ALPHA_RESPONSE_FACTOR, 1.0)
    }

    /// 单行透明度弹簧到 `alpha_settle_ms` 即视为完成（之后 alpha 精确 1 / 0）。
    pub fn alpha_settle_ms(&self) -> f32 {
        self.response_ms * HANDOFF_ALPHA_RESPONSE_FACTOR * HANDOFF_SPRING_SETTLE_FACTOR
    }

    /// 从过渡起点到新 L2 收敛的总时长（毫秒）= enter_delay + stagger + settle。
    pub fn total_ms(&self) -> f32 {
        self.enter_delay_ms + self.stagger_ms + self.settle_ms
    }
}

/// 换行过渡规格：单行 / 成对两档。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransitionSpec {
    pub single: TransitionTiming,
    pub paired: TransitionTiming,
}

impl TransitionSpec {
    /// 按是否成对双行选择时长。
    pub fn timing(&self, paired: bool) -> TransitionTiming {
        if paired { self.paired } else { self.single }
    }
}

/// 歌词生效结果。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LyricEffective {
    pub cur_slot: Rect,
    pub next_slot: Rect,
    /// 字号 Px（当前行 / 下一行；三场景统一跟随用户 `lyric_cur_epx`，下一行恒 `cur − 3 Epx`）。
    pub font_px: (i32, i32),
    /// 已唱 / 未唱 / 下一行绝对墨色（批次 8 解耦；`ink_next == ink_rest`）。
    pub ink_lit: Rgba,
    pub ink_rest: Rgba,
    pub ink_next: Rgba,
    /// 下一行统一 500 字重（medium=true）。
    pub next_medium_weight: bool,
    pub legibility: LegibilityPlan,
    pub line_transition: TransitionSpec,
}

/// 频谱生效结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpectrumEffective {
    pub rect: Rect,
    pub vertical: bool,
    pub baseline_edge: PhysicalEdge,
    /// 主频谱最终基色 RGB（`Cover`/`Foreground` 优先级由调用方把封面主色/歌词色传入）。
    pub color_rgb: [u8; 3],
    pub growth_px: i32,
    pub band_count: usize,
}

/// sRGB 8-bit 通道 → 线性光（WCAG 2.x）。
fn srgb_to_linear(c: u8) -> f32 {
    let s = c as f32 / 255.0;
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG 相对亮度（sRGB，0..=1）。
pub fn wcag_relative_luminance(rgb: [u8; 3]) -> f32 {
    0.2126 * srgb_to_linear(rgb[0]) + 0.7152 * srgb_to_linear(rgb[1]) + 0.0722 * srgb_to_linear(rgb[2])
}

/// WCAG 对比度（1.0..=21.0）。
pub fn wcag_contrast(a: [u8; 3], b: [u8; 3]) -> f32 {
    let la = wcag_relative_luminance(a);
    let lb = wcag_relative_luminance(b);
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// sRGB 空间 alpha 合成：`fg` 以 `alpha` 叠在不透明 `bg` 上。
pub fn composite_over(bg: [u8; 3], fg: [u8; 3], alpha: f32) -> [u8; 3] {
    let a = if alpha.is_finite() { alpha.clamp(0.0, 1.0) } else { 0.0 };
    let ch = |b: u8, f: u8| -> u8 { ((f as f32 * a) + (b as f32 * (1.0 - a))).round().clamp(0.0, 255.0) as u8 };
    [ch(bg[0], fg[0]), ch(bg[1], fg[1]), ch(bg[2], fg[2])]
}

/// 歌词墨色（可带 alpha）叠到 `bg_est` 上的可见色。
fn visible_ink(ink: Rgba, bg: [u8; 3]) -> [u8; 3] {
    composite_over(bg, [ink.r, ink.g, ink.b], ink.a as f32 / 255.0)
}

/// 柔罩极性：亮墨（`luminance(ink) >= 0.45`）配深柔罩，暗墨配浅柔罩。
pub fn backing_polarity_for_rgb(ink_rgb: [u8; 3]) -> BackingPolarity {
    if wcag_relative_luminance(ink_rgb) >= 0.45 {
        BackingPolarity::Dark
    } else {
        BackingPolarity::Light
    }
}

/// 柔罩极性（带 alpha 的墨色按 RGB 判定；与主题无关）。
pub fn backing_polarity(ink: Rgba) -> BackingPolarity {
    backing_polarity_for_rgb([ink.r, ink.g, ink.b])
}

/// 局部背景估算 `bg_est`（零读屏，UI_SPEC §3.2）。
pub fn estimate_bg(cfg: &Config, ctx: &RenderContext) -> [u8; 3] {
    match ctx.scene {
        MediaBarScene::Stillwater => {
            if ctx.material == BackgroundMaterial::Frosted {
                // 磨砂：backdrop_tint(style, accent, dark) 按底色层强度叠在任务栏合成基线灰上。
                let base = [0x69u8, 0x69, 0x69]; // appearance::TASKBAR_TRANSLUCENT_DARK
                let tint = backdrop_tint(cfg.background.style, None, ctx.theme_dark);
                let a = background_base_alpha(cfg.background.strength) as f32 / 255.0;
                composite_over(base, [tint.r, tint.g, tint.b], a)
            } else {
                // 静水透明：任务栏半透明合成基线色（实测灰度 ≈105）。
                [0x69, 0x69, 0x69]
            }
        }
    }
}

/// 由墨色与背景计算自动柔罩（§14.1）：与场景无关，只取决于墨色与背景对比度。
pub fn resolve_scrim(ink: Rgba, bg_est: [u8; 3]) -> ScrimSpec {
    let ink_vis = visible_ink(ink, bg_est);
    let polarity = backing_polarity(ink);
    let scrim_rgb = match polarity {
        BackingPolarity::Dark => [3u8, 6, 11],
        BackingPolarity::Light => [255u8, 255, 255],
    };
    let mut alpha = 0.0f32;
    if wcag_contrast(ink_vis, bg_est) < 4.5 {
        // 对比不足：在 [0, 0.62] 内找最小 alpha 使外圈合成色对墨色 ≥ 4.5。
        let mut lo = 0.0f32;
        let mut hi = 0.62f32;
        for _ in 0..32 {
            let mid = (lo + hi) * 0.5;
            let comp = composite_over(bg_est, scrim_rgb, mid);
            if wcag_contrast(ink_vis, comp) >= 4.5 {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        alpha = hi;
    }
    ScrimSpec {
        rgb: scrim_rgb,
        alpha,
        pad_epx: 4.0,
        feather_epx: 10.0,
    }
}

/// 解析歌词生效结果。
pub fn resolve_lyrics(cfg: &Config, ctx: &RenderContext, lay: &LayoutOutput) -> LyricEffective {
    let dpi = dpi_or_base(ctx.dpi);
    let cur_epx = i32::from(cfg.lyric_cur_epx);
    let next_epx = i32::from(cfg.lyric_next_epx());
    let font_px = crate::layout::lyric_font_px_from(cur_epx, next_epx, dpi);

    let alpha_of = |pct: u8| -> u8 { (f32::from(pct.min(100)) * 2.55).round() as u8 };
    let lit_rgb = cfg.lyrics.karaoke.lit_color.rgb();
    let rest_rgb = cfg.lyrics.karaoke.rest_color.rgb();
    let ink_lit = Rgba::new(
        lit_rgb[0],
        lit_rgb[1],
        lit_rgb[2],
        alpha_of(cfg.lyrics.karaoke.lit_opacity),
    );
    let ink_rest = Rgba::new(
        rest_rgb[0],
        rest_rgb[1],
        rest_rgb[2],
        alpha_of(cfg.lyrics.karaoke.rest_opacity),
    );
    let ink_next = ink_rest;

    let bg_est = estimate_bg(cfg, ctx);
    let scrim = resolve_scrim(ink_lit, bg_est);
    let ink_vis = visible_ink(ink_lit, bg_est);
    let contrast_on_bg = wcag_contrast(ink_vis, bg_est);
    let contrast_with_scrim = wcag_contrast(ink_vis, composite_over(bg_est, scrim.rgb, scrim.alpha));
    let polarity = backing_polarity(ink_lit);
    let legibility = LegibilityPlan {
        bg_est,
        polarity,
        scrim,
        contrast_on_bg,
        contrast_with_scrim,
    };

    // v2.2 L1「接力」：单行与成对行同表同 D（现行短 180 / 300 / 长 480 ms）。
    let duration = cfg.lyrics.motion.duration;
    let line_timing = TransitionTiming::from_total_ms(duration.duration_ms(false) as f32);
    let line_transition = TransitionSpec {
        single: line_timing,
        paired: line_timing,
    };

    LyricEffective {
        cur_slot: lay.lyrics_cur,
        next_slot: lay.lyrics_next,
        font_px,
        ink_lit,
        ink_rest,
        ink_next,
        next_medium_weight: true,
        legibility,
        line_transition,
    }
}

/// 解析频谱生效结果：四边物理基线与生长跨度。
pub fn resolve_spectrum(cfg: &Config, ctx: &RenderContext, lay: &LayoutOutput, lit_rgb: [u8; 3]) -> SpectrumEffective {
    let rect = lay.spectrum;
    let edge = ctx.edge;
    let vertical = edge.orientation() == Orientation::Vertical;
    let grow_full = if vertical { rect.w } else { rect.h };
    // 与原生频谱绘制共用同一份算式（preview::growth_px）。
    let growth_px = crate::preview::growth_px(grow_full, cfg.spectrum.height_percent);
    let color_rgb = match cfg.spectrum.color_source {
        SpectrumColorSource::Foreground => lit_rgb,
        // core 不读封面像素：`Cover` 在此仅返回兜底前景色，应用层在拿到封面主色后
        // 自行覆盖（见 `meowody-app/src/spectrum_view.rs`）。
        SpectrumColorSource::Cover => lit_rgb,
    };
    SpectrumEffective {
        rect,
        vertical,
        baseline_edge: edge.physical_edge(),
        color_rgb,
        growth_px,
        band_count: cfg.spectrum.band_count as usize,
    }
}

/// 设置页诊断用的方向标签（UI_SPEC §5.7）。
pub const fn resolve_direction_label(edge: TaskbarEdge) -> &'static str {
    match edge {
        TaskbarEdge::Bottom => "自动 · 横排（底部）",
        TaskbarEdge::Top => "自动 · 横排（顶部）",
        TaskbarEdge::Left => "自动 · 竖排（左侧）",
        TaskbarEdge::Right => "自动 · 竖排（右侧）",
    }
}

/// 某档过渡的时长文字（设置页诊断用；保持与 `LyricMotionDuration` 同源）。
pub fn duration_label(duration: LyricMotionDuration) -> &'static str {
    match duration {
        LyricMotionDuration::Short => "short",
        LyricMotionDuration::Normal => "normal",
        LyricMotionDuration::Long => "long",
    }
}

/// 预设间距的 Epx 列间隙（仅测试/诊断辅助）。
pub fn spacing_column_gap_epx(preset: LyricSpacingPreset) -> i32 {
    let pct = preset.internal_scale_percent() as i32;
    ((px_from_epx(4, 96) * pct + 50) / 100).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LyricColorPreset, LyricsConfig, MediaBarConfig};

    #[test]
    fn wcag_contrast_known_values() {
        assert!((wcag_contrast([255, 255, 255], [0, 0, 0]) - 21.0).abs() < 1e-3);
        assert!((wcag_contrast([255, 255, 255], [255, 255, 255]) - 1.0).abs() < 1e-3);
        // 浅色底上白字接近 1.05:1
        let cr = wcag_contrast([255, 255, 255], [0xFB, 0xF3, 0xE7]);
        assert!(cr < 1.2, "白字在浅色底上应接近 1.05:1，实得 {cr}");
    }

    #[test]
    fn light_ink_uses_dark_scrim_and_dark_ink_uses_light_scrim() {
        let mut cfg = Config::default();
        cfg.lyrics.karaoke.lit_color = crate::config::LyricColorPreset::White;
        cfg.lyrics.karaoke.lit_opacity = 100;
        let ctx = RenderContext {
            scene: MediaBarScene::Stillwater,
            material: BackgroundMaterial::Frosted,
            backdrop_alpha: 1.0,
            ..RenderContext::default()
        };
        let lay = LayoutOutput::EMPTY;
        let light = resolve_lyrics(&cfg, &ctx, &lay);
        assert_eq!(light.legibility.polarity, BackingPolarity::Dark);
        assert_eq!(light.legibility.scrim.rgb, [3, 6, 11], "亮墨配深柔罩");

        cfg.lyrics.karaoke.lit_color = crate::config::LyricColorPreset::Black;
        let dark = resolve_lyrics(&cfg, &ctx, &lay);
        assert_eq!(dark.legibility.polarity, BackingPolarity::Light);
        assert_eq!(dark.legibility.scrim.rgb, [255, 255, 255], "暗墨配浅柔罩");
    }

    #[test]
    fn transparent_stillwater_does_not_add_unneeded_scrim() {
        let cfg = Config::default();
        let ctx = RenderContext {
            scene: MediaBarScene::Stillwater,
            material: BackgroundMaterial::Transparent,
            backdrop_alpha: 0.0,
            ..RenderContext::default()
        };
        let eff = resolve_lyrics(&cfg, &ctx, &LayoutOutput::EMPTY);
        // 默认白色歌词在透明底（静水半透灰）上已足够清晰，不再需要柔罩。
        assert_eq!(eff.legibility.scrim.alpha, 0.0);
        assert!(eff.legibility.contrast_on_bg >= 4.5);
        assert_eq!(eff.legibility.contrast_with_scrim, eff.legibility.contrast_on_bg);
    }

    #[test]
    fn v22_transparent_white_ink_soft_scrim_keeps_contrast_above_4_5_on_bright_bg_with_refinement() {
        // 白字在亮底上的等效外圈对比度必须 ≥4.5（不是 1.05 的白上白）。
        let scrim = resolve_scrim(Rgba::new(255, 255, 255, 255), [0xFB, 0xF3, 0xE7]);
        assert!(scrim.alpha > 0.0 && scrim.alpha <= 0.62);
        let comp = composite_over([0xFB, 0xF3, 0xE7], scrim.rgb, scrim.alpha);
        assert!(wcag_contrast([255, 255, 255], comp) >= 4.5);
    }

    #[test]
    fn v22_scrim_combo_stillwater_ink_colors_and_opacities_meet_contrast() {
        for scene in MediaBarScene::ALL {
            for color in [LyricColorPreset::White, LyricColorPreset::Black] {
                for opacity in [100u8, 80, 30] {
                    let mut cfg = Config::default();
                    cfg.lyrics.karaoke.enabled = true;
                    cfg.lyrics.karaoke.lit_color = color;
                    cfg.lyrics.karaoke.rest_color = color;
                    cfg.lyrics.karaoke.lit_opacity = opacity;
                    cfg.lyrics.karaoke.rest_opacity = opacity;
                    let ctx = RenderContext {
                        scene,
                        ..RenderContext::default()
                    };
                    let eff = resolve_lyrics(&cfg, &ctx, &LayoutOutput::EMPTY);
                    let scrim = eff.legibility.scrim;
                    assert!(
                        scrim.alpha >= 0.0 && scrim.alpha <= 0.62,
                        "scene={scene:?} color={color:?} opacity={opacity} alpha={}",
                        scrim.alpha
                    );
                    let cr = eff.legibility.contrast_with_scrim;
                    assert!(
                        scrim.alpha == 0.0 || cr >= 4.5,
                        "scene={scene:?} color={color:?} opacity={opacity} alpha={} CR={}",
                        scrim.alpha,
                        cr
                    );
                }
            }
        }
    }

    /// v2.2 P2-3：`resolve_scrim` 的边界 —— 「刚好达标」与「差一点达标」必须是一条明确的分界。
    #[test]
    fn p2_3_resolve_scrim_boundary_between_no_scrim_and_scrim() {
        let ink = Rgba::new(255, 255, 255, 255);
        let mut no_scrim_max: Option<u8> = None;
        let mut needs_scrim_min: Option<u8> = None;
        for g in 0u8..=255 {
            let s = resolve_scrim(ink, [g, g, g]);
            if s.alpha == 0.0 {
                no_scrim_max = Some(g);
            } else if needs_scrim_min.is_none() {
                needs_scrim_min = Some(g);
            }
        }
        let a = no_scrim_max.expect("深色底上白字必然不需要柔罩");
        let b = needs_scrim_min.expect("亮底上白字必然需要柔罩");
        assert_eq!(b, a + 1, "阈值必须是一条明确的边界（α=0 与 α>0 相邻）");
        assert!(
            wcag_contrast(visible_ink(ink, [a, a, a]), [a, a, a]) >= 4.5,
            "α=0 侧必须达标（灰度 {a}）"
        );
        assert!(
            wcag_contrast(visible_ink(ink, [b, b, b]), [b, b, b]) < 4.5,
            "α>0 侧必须不达标（灰度 {b}）"
        );
    }

    /// v2.2 P2-3：`resolve_scrim` 取到的必须是**最小**够用 alpha（不过冲）。
    #[test]
    fn p2_3_resolve_scrim_alpha_is_the_minimum_that_reaches_4_5() {
        let ink = Rgba::new(255, 255, 255, 255);
        let bg = [0xC0, 0xC0, 0xC0];
        let s = resolve_scrim(ink, bg);
        assert!(s.alpha > 0.0 && s.alpha < 0.62, "这一档不该饱和：alpha={}", s.alpha);
        let ink_vis = visible_ink(ink, bg);
        assert!(
            wcag_contrast(ink_vis, composite_over(bg, s.rgb, s.alpha)) >= 4.5,
            "取到的 alpha 必须达标"
        );
        assert!(
            wcag_contrast(ink_vis, composite_over(bg, s.rgb, s.alpha - 0.01)) < 4.5,
            "再少 0.01 就不达标 ⇒ 取到的是最小 alpha（不是随便一个够用的值）"
        );
    }

    /// v2.2 P2-3：够不到 4.5 时必须**饱和在上限**（不许越过 0.62，也不许假装达标）。
    #[test]
    fn p2_3_resolve_scrim_saturates_at_upper_bound_when_target_is_unreachable() {
        // 低不透明度的白字在静水准灰底上：墨色本身几乎看不见，0.62 的柔罩也拉不到 4.5。
        let ink = Rgba::new(255, 255, 255, 40);
        let bg = [0x69, 0x69, 0x69];
        let s = resolve_scrim(ink, bg);
        assert_eq!(s.alpha, 0.62, "够不到 4.5 时必须饱和在上限");
        assert!(
            wcag_contrast(visible_ink(ink, bg), composite_over(bg, s.rgb, 0.62)) < 4.5,
            "前提：这一档确实够不到 4.5"
        );
    }

    /// v2.2 P2-3：`resolve_scrim` 的极性与取值范围（任意输入都不得越界）。
    #[test]
    fn p2_3_resolve_scrim_polarity_and_bounds_hold_for_every_input() {
        for g in 0u8..=255 {
            for ink in [
                Rgba::new(255, 255, 255, 255),
                Rgba::new(0, 0, 0, 255),
                Rgba::new(255, 255, 255, 77),
                Rgba::new(0, 0, 0, 77),
            ] {
                let s = resolve_scrim(ink, [g, g, g]);
                assert!(
                    s.alpha >= 0.0 && s.alpha <= 0.62,
                    "alpha 越界：{s:?} ink={ink:?} bg={g}"
                );
                let expected = match backing_polarity(ink) {
                    BackingPolarity::Dark => [3u8, 6, 11],
                    BackingPolarity::Light => [255u8, 255, 255],
                };
                assert_eq!(s.rgb, expected, "极性错：ink={ink:?} bg={g}");
                assert_eq!(s.pad_epx, 4.0);
                assert_eq!(s.feather_epx, 10.0);
            }
        }
    }

    #[test]
    fn transition_duration_three_tiers_match_spec() {
        let mk = |d| {
            let mut cfg = Config::default();
            cfg.lyrics.motion.duration = d;
            resolve_lyrics(&cfg, &RenderContext::default(), &LayoutOutput::EMPTY).line_transition
        };
        use LyricMotionDuration::*;
        // 弹簧过渡：D 为各档感知时长；response / settle / 入场延迟 / 错峰按固定比例派生，
        // 位移幅度与阻尼比是常量。
        for (tier, d_ms) in [(Short, 180.0), (Normal, 300.0), (Long, 480.0)] {
            let t = mk(tier);
            assert_eq!(t.single, t.paired, "{tier:?}: 单行与成对行同表同 D");
            for spec in [t.single, t.paired] {
                let response = d_ms * HANDOFF_SPRING_RESPONSE_FRACTION;
                assert!(
                    (spec.response_ms - response).abs() < 1e-3,
                    "{tier:?}: response_ms 应为 D×0.72"
                );
                assert_eq!(
                    spec.damping_ratio, HANDOFF_SPRING_DAMPING_RATIO,
                    "{tier:?}: 阻尼比固定 1.0（临界阻尼）"
                );
                assert!(
                    (spec.settle_ms - response * HANDOFF_SPRING_SETTLE_FACTOR).abs() < 1e-3,
                    "{tier:?}: settle_ms 应为 response×1.25"
                );
                assert!(
                    (spec.enter_delay_ms - d_ms * HANDOFF_ENTER_DELAY_FRACTION).abs() < 1e-3,
                    "{tier:?}: enter_delay_ms 应为 D×0.34"
                );
                assert!(
                    (spec.stagger_ms - d_ms * HANDOFF_STAGGER_FRACTION).abs() < 1e-3,
                    "{tier:?}: stagger_ms 应为 D×0.12"
                );
                assert!(
                    (spec.total_ms() - d_ms * 1.36).abs() < 1e-3,
                    "{tier:?}: total_ms 应为 1.36D（含 L2 错峰与收敛）"
                );
                let alpha_spring = spec.alpha_spring();
                assert!(
                    (alpha_spring.response_ms - response * HANDOFF_ALPHA_RESPONSE_FACTOR).abs() < 1e-3,
                    "{tier:?}: alpha 弹簧响应 = response×0.72"
                );
                assert_eq!(alpha_spring.damping_ratio, 1.0, "{tier:?}: alpha 临界阻尼无过冲");
                assert!(
                    (spec.alpha_settle_ms() - response * HANDOFF_ALPHA_RESPONSE_FACTOR * HANDOFF_SPRING_SETTLE_FACTOR)
                        .abs()
                        < 1e-3,
                    "{tier:?}: alpha 收敛时刻"
                );
                assert_eq!(
                    spec.exit_shift_epx, HANDOFF_EXIT_SHIFT_EPX,
                    "{tier:?}: 旧行离场位移不随档位变化"
                );
                assert_eq!(
                    spec.enter_shift_epx, HANDOFF_ENTER_SHIFT_EPX,
                    "{tier:?}: 新行起始偏移不随档位变化"
                );
            }
        }
    }

    #[test]
    fn next_line_medium_and_font_follow_user_size_in_all_scenes() {
        let cfg = Config {
            lyric_cur_epx: 21,
            ..Config::default()
        };
        for scene in MediaBarScene::ALL {
            let ctx = RenderContext {
                scene,
                dpi: 96,
                ..RenderContext::default()
            };
            let eff = resolve_lyrics(&cfg, &ctx, &LayoutOutput::EMPTY);
            assert_eq!(eff.font_px, (21, 18), "scene={scene:?}");
            assert!(eff.next_medium_weight);
            assert_eq!(eff.ink_next, eff.ink_rest);
        }
    }

    #[test]
    fn direction_labels_match_spec() {
        assert_eq!(resolve_direction_label(TaskbarEdge::Left), "自动 · 竖排（左侧）");
        assert_eq!(resolve_direction_label(TaskbarEdge::Right), "自动 · 竖排（右侧）");
        assert_eq!(resolve_direction_label(TaskbarEdge::Bottom), "自动 · 横排（底部）");
        assert_eq!(resolve_direction_label(TaskbarEdge::Top), "自动 · 横排（顶部）");
    }

    #[test]
    fn spectrum_effective_reports_physical_baseline_edge_four_ways() {
        let cfg = Config::default();
        let lay = LayoutOutput {
            cover: Rect::ZERO,
            spectrum: Rect::from_xywh(0, 0, 96, 48),
            lyrics_cur: Rect::ZERO,
            lyrics_next: Rect::ZERO,
            rotation_deg: 0,
        };
        for (edge, want) in [
            (TaskbarEdge::Bottom, PhysicalEdge::Bottom),
            (TaskbarEdge::Top, PhysicalEdge::Top),
            (TaskbarEdge::Left, PhysicalEdge::Left),
            (TaskbarEdge::Right, PhysicalEdge::Right),
        ] {
            let ctx = RenderContext {
                edge,
                ..RenderContext::default()
            };
            let eff = resolve_spectrum(&cfg, &ctx, &lay, [255, 255, 255]);
            assert_eq!(eff.baseline_edge, want);
        }
    }

    #[test]
    fn spacing_preset_gap_helper_is_consistent() {
        assert_eq!(spacing_column_gap_epx(LyricSpacingPreset::Compact), 3);
        assert_eq!(spacing_column_gap_epx(LyricSpacingPreset::Balanced), 4);
        assert_eq!(spacing_column_gap_epx(LyricSpacingPreset::Rich), 6);
        // 配置字段完整性（避免以后字段改名未同步）。
        let _ = (LyricsConfig::default(), MediaBarConfig::default());
    }
}
