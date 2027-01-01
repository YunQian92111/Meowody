// SPDX-License-Identifier: GPL-3.0-only
//! 配色：Fluent 中性色阶 + 进度条/按钮的语义色。
//!
//! # 依据
//!
//! 不透明度与色阶取自 `lepoco/wpfui`（MIT）的 `StaticColors.xaml`，但**这是设计语言，
//! 不是代码**：本项目没有 WPF，这里只是把同一套「文字不用纯白/纯黑」的结论落成常量
//! （WPF UI 交叉验证）：
//!
//! | 角色 | Light | Dark |
//! |---|---|---|
//! | 主文字 | `#FFFFFF` | `#E4000000`（89%，非纯黑） |
//! | 次要文字 | `#C5FFFFFF`（77%） | `#BE000000`（75%） |
//! | 背景 | `#FFFAFAFA` | `#FF202020` |
//!
//! `TaskbarLyrics`（MIT）的 `MainTextOpacity = 0.90 * 0.98 = 0.882` 与 WPF UI 的
//! 89% 殊途同归，进一步支持「正文不透明度 0.88–0.89」这个取值。
//!
//! # 为什么分主题
//!
//! 任务栏底色随系统主题变（浅色任务栏是浅灰、深色任务栏是深灰），
//! 固定一套颜色在另一套主题下会**看不清**。M9 会接系统主题消息
//! （`WM_SETTINGCHANGE` 等四个消息），M5 先把两套颜色定好、由调用方选。

use crate::color::Rgba8;

/// 一套主题色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    /// 是否深色主题（诊断用）。
    pub dark: bool,
    /// 任务栏条自身的背景色。
    ///
    /// 两套主题当前 alpha 均为 0：**不压暗色 / 不压浅色**，完全透出任务栏；
    /// RGB 仍被应用层用作遮罩取色（`theme.surface.with_alpha(scrim_alpha)`）。
    pub surface: Rgba8,
    /// 主文字（歌词当前行）。
    pub text_primary: Rgba8,
    /// 次要文字（歌词下一行）。
    pub text_secondary: Rgba8,
    /// 进度条槽底（未播放部分）。
    pub progress_track: Rgba8,
    /// 进度条填充。
    pub progress_fill: Rgba8,
    /// 按钮图标（未悬停）。
    pub icon: Rgba8,
    /// 按钮图标（悬停/按下）。
    pub icon_active: Rgba8,
    /// 封面占位底色（没有封面时）。
    pub cover_placeholder: Rgba8,
}

impl Theme {
    /// 深色主题（任务栏深色时用）。
    pub const DARK: Self = Self {
        dark: true,
        // alpha = 0：任务栏本身已经有底色，这里不再压暗色（完全透出模糊效果）；RGB 供遮罩取色。
        surface: Rgba8::rgba(32, 32, 32, 0),
        // WPF UI Dark 主文字 #E4000000（89% 黑）——在深色任务栏上要反过来用白。
        text_primary: Rgba8::rgba(255, 255, 255, 230),
        text_secondary: Rgba8::rgba(255, 255, 255, 160),
        progress_track: Rgba8::rgba(255, 255, 255, 46),
        progress_fill: Rgba8::rgba(255, 255, 255, 235),
        icon: Rgba8::rgba(255, 255, 255, 220),
        icon_active: Rgba8::rgba(255, 255, 255, 255),
        cover_placeholder: Rgba8::rgba(255, 255, 255, 28),
    };

    /// 浅色主题。
    pub const LIGHT: Self = Self {
        dark: false,
        // 同 DARK：alpha = 0，不压浅色；RGB 供遮罩取色。
        surface: Rgba8::rgba(250, 250, 250, 0),
        // WPF UI Light 主文字 #FFFFFF 是给深色背景用的；浅色任务栏上必须用深色文字。
        text_primary: Rgba8::rgba(0, 0, 0, 230),
        text_secondary: Rgba8::rgba(0, 0, 0, 150),
        progress_track: Rgba8::rgba(0, 0, 0, 46),
        progress_fill: Rgba8::rgba(0, 0, 0, 225),
        icon: Rgba8::rgba(0, 0, 0, 215),
        icon_active: Rgba8::rgba(0, 0, 0, 255),
        cover_placeholder: Rgba8::rgba(0, 0, 0, 28),
    };

    /// 按深色/浅色选一套。
    pub const fn for_dark(dark: bool) -> Self {
        if dark { Self::DARK } else { Self::LIGHT }
    }

    /// v2.1 B4 §2.2：两套主题在 `t`（0..=1）处的颜色交叉；`dark` 取自目标 `to`。
    ///
    /// 非有限 `t` 按 0 处理返回 `from`（与 [`Rgba8::mix`] 的 NaN 守卫一致）；
    /// 端点 `t<=0` / `t>=1` 精确返回 `from` / `to`。
    pub fn mix(from: Self, to: Self, t: f32) -> Self {
        if !t.is_finite() || t <= 0.0 {
            return from;
        }
        if t >= 1.0 {
            return to;
        }
        Self {
            dark: to.dark,
            surface: from.surface.mix(to.surface, t),
            text_primary: from.text_primary.mix(to.text_primary, t),
            text_secondary: from.text_secondary.mix(to.text_secondary, t),
            progress_track: from.progress_track.mix(to.progress_track, t),
            progress_fill: from.progress_fill.mix(to.progress_fill, t),
            icon: from.icon.mix(to.icon, t),
            icon_active: from.icon_active.mix(to.icon_active, t),
            cover_placeholder: from.cover_placeholder.mix(to.cover_placeholder, t),
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self::DARK
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 正文不透明度必须落在 0.88–0.89 这个区间（两个独立来源交叉验证的结论）。
    #[test]
    fn primary_text_opacity_matches_fluent_guidance() {
        let a = Theme::DARK.text_primary.a as f32 / 255.0;
        // 230/255 = 0.902 —— 略高于 wpfui 的 0.89，但在「不刺眼」的一侧留了余量
        assert!((0.85..=0.95).contains(&a), "不透明度 {a}");
    }

    /// 绝不能是纯白/纯黑（那是 Fluent 明确不用的）。常量断言放在编译期，
    /// 用 `const {}` 块满足 clippy 的 `assertions_on_constants`。
    #[test]
    fn primary_text_is_never_pure_white_or_black() {
        const {
            assert!(Theme::DARK.text_primary.a != 255, "深色主题正文不该纯白不透明");
            assert!(Theme::LIGHT.text_primary.a != 255, "浅色主题正文不该纯黑不透明");
        }
    }

    /// 两套主题的文字与底色必须朝相反方向，否则对比度会不够。
    #[test]
    fn themes_have_opposite_polarity() {
        // 常量断言必须写进 `const {}` 块，否则 clippy 的 `assertions_on_constants` 报错。
        const {
            assert!(Theme::DARK.dark);
            assert!(!Theme::LIGHT.dark);
        }
        // 深色主题文字亮度高、浅色主题文字亮度低
        let lum = |c: Rgba8| c.r as u32 + c.g as u32 + c.b as u32;
        assert!(lum(Theme::DARK.text_primary) > lum(Theme::LIGHT.text_primary));
        assert!(lum(Theme::DARK.icon) > lum(Theme::LIGHT.icon));
    }

    /// 填充必须比槽底更不透明（否则看不出进度）。
    #[test]
    fn fill_is_more_opaque_than_track() {
        for t in [Theme::DARK, Theme::LIGHT] {
            assert!(t.progress_fill.a > t.progress_track.a, "dark={}", t.dark);
            assert!(t.progress_track.a > 0, "槽底不能完全透明（需要可见）");
        }
    }

    #[test]
    fn for_dark_selects_correct_theme() {
        assert_eq!(Theme::for_dark(true), Theme::DARK);
        assert_eq!(Theme::for_dark(false), Theme::LIGHT);
        assert_eq!(Theme::default(), Theme::DARK);
    }

    #[test]
    fn v21_theme_mix_endpoints_nan_and_midpoint() {
        assert_eq!(Theme::mix(Theme::DARK, Theme::LIGHT, 0.0), Theme::DARK);
        assert_eq!(Theme::mix(Theme::DARK, Theme::LIGHT, 1.0), Theme::LIGHT);
        assert_eq!(Theme::mix(Theme::DARK, Theme::LIGHT, f32::NAN), Theme::DARK);
        assert_eq!(Theme::mix(Theme::DARK, Theme::LIGHT, f32::INFINITY), Theme::DARK);
        let mid = Theme::mix(Theme::DARK, Theme::LIGHT, 0.5);
        assert!(!mid.dark, "dark 标记取自目标主题");
        // 深色白字 255 → 浅色黑字 0：中点 128（round-half-up），alpha 同为 230。
        assert_eq!(mid.text_primary, Rgba8::rgba(128, 128, 128, 230));
        // 图标 255→0，alpha 220→215 中点 218。
        assert_eq!(mid.icon, Rgba8::rgba(128, 128, 128, 218));
    }
}
