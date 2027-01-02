// SPDX-License-Identifier: GPL-3.0-only
//! meowody-core —— 纯函数层。
//!
//! 本 crate 是整条依赖链的叶子：它不依赖 `windows`，不依赖任何其它 meowody crate，
//! 也不允许出现不安全的代码（`#![forbid(unsafe_code)]`）。
//!
//! 这里放的是需求里所有「必须是纯函数、必须能 `cargo test` 覆盖、不依赖真实任务栏」
//! 的部分（AC-NF6.1）：
//!
//! | 模块 | 内容 | 对应需求 |
//! |---|---|---|
//! | [`units`] | Epx/Px 换算、§5.2 全部尺寸常量 | §3、§5.2、AC-8.1、AC-MD1.3 |
//! | [`geometry`] | `Rect`、`TaskbarEdge`、`PhysicalEdge`、`Rotation` | §5.1、§5.3 |
//! | [`layout`] | `compute_layout` 四向布局 | §5.4、AC-3.1、AC-3.5、AC-4.4、AC-6.2、AC-6.3、AC-8.3、AC-MD3.1 |
//! | [`strip`] | `strip_start` 间隙计算（移植自 `mgvs/winstats`，MIT） | §8.4 |
//! | [`sizing`] | host 长边推导、避让档位表、升降死区 | AC-8.1、AC-8.2、AC-8.3、AC-8.4 |
//! | [`progress`] | 进度比例、三态显示判定、位置推算与时钟外推 | AC-3.2、AC-3.3、AC-3.4 |
//! | [`input`] | 鼠标点 → 界面元素的命中映射 | AC-2.1、AC-2.2、AC-3.2 |
//! | [`interaction`] | 鼠标事件流 → 界面动作（播放控制与封面点按；进度条只读） | AC-2.1、AC-2.4、AC-3.6 |
//! | [`config`] | 配置结构、默认值、取值范围、迁移与校验 | §8.7、AC-4.7、AC-6.5、AC-NF7.4、AC-MD2.4 |
//!
//! **全项目只有这里能做 DPI 换算**。任何其它模块自己写 `* dpi / 96` 都算缺陷（§3）。

#![forbid(unsafe_code)]

pub mod appearance;
pub mod backdrop;
pub mod config;
pub mod cover_palette;
pub mod eases;
pub mod effective;
pub mod geometry;
pub mod input;
pub mod interaction;
pub mod layout;
pub mod preview;
pub mod progress;
pub mod sizing;
pub mod spring;
pub mod strip;
pub mod units;

pub use backdrop::{
    ACCENT_MIN_CHROMA, ACCENT_MIN_MAX_CHANNEL, BACKDROP_FADE_FRAMES, BG_BASE_MAX_ALPHA, BG_BORDER_ALPHA_DARK,
    BG_BORDER_ALPHA_LIGHT, BG_EDGE_FEATHER_PX, BG_FADE_FRAMES, BG_PANEL_INSET_EPX, BG_PANEL_RADIUS_EPX,
    BG_TEXTURE_MAX_ALPHA, BackdropParams, COVER_DARK_ACCENT_MIX, COVER_LIGHT_ACCENT_MIX, MAX_BACKDROP_PIXELS,
    TONE_GATE_HOLD_MS, TONE_HYSTERESIS_MS, ToneGate, accent_is_valid, backdrop_border, backdrop_fade_frames_for,
    backdrop_tint, background_base_alpha, background_fade_frames_for, background_texture_alpha, background_visible,
    bake_backdrop, blur_cover_texture,
};
pub use config::{
    BACKGROUND_STRENGTH_DEFAULT_PERCENT, BACKGROUND_STRENGTH_MAX_PERCENT, BACKGROUND_STRENGTH_MIN_PERCENT,
    BACKGROUND_TEXTURE_OPACITY_DEFAULT_PERCENT, BACKGROUND_TEXTURE_OPACITY_MAX_PERCENT,
    BACKGROUND_TEXTURE_OPACITY_MIN_PERCENT, BAND_COUNT_DEFAULT, BAND_COUNT_MAX, BAND_COUNT_MIN, BackgroundConfig,
    BackgroundMaterial, BackgroundStyle, CONFIG_VERSION, COVER_MARGIN_MAX_EPX, COVER_MARGIN_MIN_EPX,
    COVER_SPECTRUM_GAP_MAX_EPX, COVER_SPECTRUM_GAP_MIN_EPX, Config, ConversionMode, DiagnosticsConfig,
    KARAOKE_FEATHER_MAX_PERCENT, KARAOKE_FEATHER_MIN_PERCENT, LYRIC_BOX_WIDTH_AUTO_EPX, LYRIC_BOX_WIDTH_MAX_EPX,
    LYRIC_BOX_WIDTH_MIN_EPX, LYRIC_CUR_EPX_DEFAULT, LYRIC_CUR_EPX_MAX, LYRIC_CUR_EPX_MIN, LYRIC_EDGE_FADE_MAX_EPX,
    LYRIC_EDGE_FADE_MIN_EPX, LYRIC_NEXT_DELTA_EPX, LYRICS_SOURCE_KUGOU, LYRICS_SOURCE_NETEASE, LYRICS_SOURCE_QQ,
    LYRICS_SOURCE_SODA, LyricAlignment, LyricColorPreset, LyricMotionDuration, LyricSpacingPreset,
    LyricsBilingualConfig, LyricsConfig, LyricsKaraokeConfig, LyricsLayoutConfig, LyricsLocalConfig, LyricsLocalMode,
    LyricsMotionConfig, LyricsOnlineRule, LyricsSourcesConfig, LyricsSpacingConfig, LyricsTextConfig, MediaBarConfig,
    MediaBarScene, MediaSourcesConfig, Migration, NEXT_LINE_OFFSET_MAX_EPX, NEXT_LINE_OFFSET_MIN_EPX,
    SPECTRUM_HEIGHT_DEFAULT_PERCENT, SPECTRUM_HEIGHT_MAX_PERCENT, SPECTRUM_HEIGHT_MIN_PERCENT,
    SPECTRUM_LYRICS_GAP_MAX_EPX, SPECTRUM_LYRICS_GAP_MIN_EPX, SPECTRUM_SAMPLE_HZ_DEFAULT, SPECTRUM_SAMPLE_HZ_MAX,
    SPECTRUM_SAMPLE_HZ_MIN, SPECTRUM_SENSITIVITY_DEFAULT_PERCENT, SPECTRUM_SENSITIVITY_MAX_PERCENT,
    SPECTRUM_SENSITIVITY_MIN_PERCENT, SettingsBackdrop, SourceSelectionMode, SpectrumCaptureSource,
    SpectrumColorSource, SpectrumConfig, SpectrumStyle, ThemeMode,
};
pub use cover_palette::{
    CoverPalette, FALLBACK_ACCENT, FALLBACK_MAIN, cover_palette, cover_palette_from_rgba, extract_cover_palette,
    mix_rgb,
};
pub use eases::{in_out_sine, in_quad, out_cubic};
pub use effective::{
    BackingPolarity, HANDOFF_ALPHA_RESPONSE_FACTOR, HANDOFF_ENTER_DELAY_FRACTION, HANDOFF_ENTER_SHIFT_EPX,
    HANDOFF_EXIT_SHIFT_EPX, HANDOFF_SPRING_DAMPING_RATIO, HANDOFF_SPRING_RESPONSE_FRACTION,
    HANDOFF_SPRING_SETTLE_FACTOR, HANDOFF_STAGGER_FRACTION, LegibilityPlan, LyricEffective, RenderContext, ScrimSpec,
    SpectrumEffective, TransitionSpec, TransitionTiming, resolve_direction_label, resolve_lyrics, resolve_scrim,
    resolve_spectrum, wcag_contrast, wcag_relative_luminance,
};
pub use geometry::{Orientation, PhysicalEdge, Rect, Rotation, TaskbarEdge};
pub use input::{HitMap, HitTarget};
pub use interaction::{Interaction, UiAction};
pub use layout::{
    LYRIC_ROW_NEXT_LIFT_EPX, LayoutInput, LayoutOutput, LayoutReport, compute_layout, compute_layout_with_report,
    lyric_font_px, lyric_font_px_from,
};
pub use progress::{
    ELAPSED_WINDOW_SECS, MIN_VISIBLE_FILL_PX, PositionTracker, ProgressDisplay, elapsed_fraction, fill_len, fraction,
    position_from_base, progress_display,
};
pub use sizing::{
    AVOIDANCE_DEFAULT_EPX, AVOIDANCE_DOWN_MARGIN_EPX, AVOIDANCE_LEVELS_EPX, AVOIDANCE_UP_MARGIN_EPX,
    NO_LYRICS_HOST_LEN_EPX, host_len_px, ideal_host_len_px, level_fitting, lyrics_slot_len_epx, lyrics_slot_len_px,
    next_level_epx,
};
pub use spring::{SPRING_DEFAULT_DAMPING_RATIO, SpringSpec, spring_displacement, spring_velocity};
pub use units::{
    BASE_DPI, COVER_DISPLAY_INSET_EPX, COVER_EDGE_EPX, HOST_LEN_EPX, LYRIC_COLUMN_GAP_EPX, LYRIC_CROSS_MARGIN_EPX,
    LYRIC_CUR_CROSS_EPX, LYRIC_CUR_EPX, LYRIC_EDGE_FADE_EPX, LYRIC_MAIN_GAP_EPX, LYRIC_NEXT_CROSS_EPX, LYRIC_NEXT_EPX,
    LYRIC_NEXT_SHIFT_EPX, SHORT_EDGE_EPX, SPACING_EPX, SPECTRUM_LEN_EPX, dpi_or_base, epx_from_px, px_from_epx,
};

/// 本 crate 的自检值：短边 Epx。M0 起的 wiring 自检一直在用，保留以免上层断链。
pub const fn self_check() -> i32 {
    SHORT_EDGE_EPX
}

#[cfg(test)]
mod tests {
    /// 换算函数与布局函数都必须在 `const` 上下文里可用（§3 要求 `const fn`）。
    #[test]
    fn conversion_is_usable_in_const_context() {
        const PX: i32 = super::px_from_epx(48, 144);
        const EPX: i32 = super::epx_from_px(72, 144);
        assert_eq!(PX, 72);
        assert_eq!(EPX, 48);
    }

    #[test]
    fn self_check_returns_short_edge() {
        assert_eq!(super::self_check(), super::SHORT_EDGE_EPX);
    }

    /// 需求 §3 给定的两条实现必须逐字一致（这是全项目唯一的换算来源）。
    #[test]
    fn conversion_formulas_match_spec_verbatim() {
        // 规范: ((epx as i64 * dpi as i64 + 48) / 96) as i32
        for dpi in [96i64, 120, 144, 192, 100, 125, 175, 225] {
            for epx in [-100i64, -1, 0, 1, 47, 48, 49, 359, 360, 361, 1440, 2560] {
                let want = ((epx * dpi + 48) / 96) as i32;
                assert_eq!(super::px_from_epx(epx as i32, dpi as u32), want, "epx={epx} dpi={dpi}");
                // 规范: ((px as i64 * 96 + dpi as i64 / 2) / dpi as i64) as i32
                let px = epx as i32;
                let want2 = ((px as i64 * 96 + dpi / 2) / dpi) as i32;
                assert_eq!(super::epx_from_px(px, dpi as u32), want2, "px={px} dpi={dpi}");
            }
        }
    }
}
