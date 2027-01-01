// SPDX-License-Identifier: GPL-3.0-only
//! 批次 5：任务栏磨砂背景的**会话侧纯逻辑**。
//!
//! 真正碰 GPU / Win32 的部分都在 [`crate::session`]，这里只放能脱离窗口与时钟单测的东西：
//!
//! - [`BackdropFade`]：不透明度淡入淡出（全量动效 8 帧 / 减弱与关闭动效 1 帧到位）；
//! - [`BackdropRecipe`]：一次烘焙的「配方」—— 尺寸、DPI、明暗、风格、封面指纹等；
//!   配方不变就完全不重烤（[_缓存_][`BackdropCache`]），省 CPU 也避免闪烁；
//! - [`coexist_hint_message`] / [`should_show_coexist_hint`]：与任务栏染色工具共存时的
//!   一次性提示文案与触发条件。
//!
//! 图层叠放顺序（自下而上）：封面模糊纹理 → 底色 → 1 px 描边，全部烘焙进一张
//! 预乘 RGBA 的整帧位图（[`meowody_core::backdrop::bake_backdrop`]），再由
//! `meowody-render` 的 `Scene::push_backdrop`（mode 2）以 `opacity` 淡入淡出。

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use meowody_core::appearance::MotionTier;
use meowody_core::backdrop::{
    BG_FADE_FRAMES, BG_PANEL_INSET_EPX, BG_PANEL_RADIUS_EPX, BackdropParams, background_fade_frames_for,
    background_texture_alpha,
};
use meowody_core::config::{BackgroundConfig, BackgroundMaterial, BackgroundStyle};
use meowody_core::px_from_epx;

/// 共存提示的标题（与托盘 / 设置里的产品名一致）。
pub const BACKDROP_COEXIST_HINT_TITLE: &str = "喵律 · 任务栏背景";

/// 把「动效档次」翻译成背景淡入淡出的帧数。
///
/// 全量动效 = [`BG_FADE_FRAMES`]（8 帧 @20 Hz = 400 ms）；减弱 / 关闭动效 = 1 帧，
/// 即变化在同一帧内**立即到位**（AC：关闭动效时不做任何过渡动画）。
pub fn backdrop_fade_frames(tier: MotionTier) -> u32 {
    background_fade_frames_for(tier, BG_FADE_FRAMES)
}

/// 背景不透明度（0.0..=1.0）的淡入淡出状态机。
///
/// 每帧调用 [`advance`](Self::advance) 推进一步：`level` 线性逼近 `wanted ? 1.0 : 0.0`，
/// 步长固定为 `1 / frames`；`frames == 1`（关闭 / 减弱动效）时一步到位。
/// 之所以按固定步长而不是指数缓动，是为了让「8 帧」在测试里精确可数、也不依赖时间。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct BackdropFade {
    level: f32,
}

impl BackdropFade {
    /// 当前不透明度（0.0 = 完全不可见，1.0 = 完全不透明）。
    pub fn level(&self) -> f32 {
        self.level
    }

    /// 当前是否真的在画（不透明度 > 0）。
    pub fn visible(&self) -> bool {
        self.level > 0.0
    }

    /// 是否还没走到目标（`wanted` 为当前应不应该显示背景）。
    pub fn animating(&self, wanted: bool) -> bool {
        self.level != self.target(wanted)
    }

    fn target(&self, wanted: bool) -> f32 {
        if wanted { 1.0 } else { 0.0 }
    }

    /// 朝 `wanted` 推一帧。返回 `true` 当且仅当 `level` 真的变了（调用方据此置 dirty）。
    ///
    /// `frames == 0` 按 1 处理，避免除零；到达目标后反复调用不再产生变化。
    pub fn advance(&mut self, wanted: bool, frames: u32) -> bool {
        let target = self.target(wanted);
        if self.level == target {
            return false;
        }
        let frames = frames.max(1);
        let before = self.level;
        if frames == 1 {
            self.level = target;
        } else {
            let step = 1.0 / frames as f32;
            self.level = if wanted {
                (self.level + step).min(target)
            } else {
                (self.level - step).max(target)
            };
        }
        self.level != before
    }
}

/// 一次烘焙的完整配方。
///
/// 只要配方逐字段相等，上次烘出来的像素就仍然有效；任何一项变了（窗口尺寸、DPI、
/// 明暗主题、风格、浓度、纹理透明度、是否底色/纹理、封面指纹……）都要重烤。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BackdropRecipe {
    /// 窗口宽（物理 px）。
    pub width: u32,
    /// 窗口高（物理 px）。
    pub height: u32,
    /// 面板四边内缩（物理 px）；默认 0 = 磨砂铺满整个 host（2026-12-19 用户反馈）。
    pub inset_px: i32,
    /// 面板圆角半径（物理 px）；默认 0 = 直角贴边，四角不留空。
    pub radius_px: i32,
    /// 当前主题是否深色（决定底色 / 边框与封面色混法）。
    pub dark: bool,
    /// 背景风格。
    pub style: BackgroundStyle,
    /// 封面强调色；`None` 或无效时「封面色」风格回落中性。
    pub accent: Option<[u8; 3]>,
    /// 背景浓度百分比。
    pub strength_percent: u8,
    /// 封面纹理透明度百分比。
    pub texture_opacity_percent: u8,
    /// 是否绘制底色层。
    pub base_layer: bool,
    /// 是否绘制封面模糊纹理层。
    pub cover_texture: bool,
    /// 纹理图源（当前屏幕上的封面）的指纹；0 = 没有可用图源。
    pub cover_key: u64,
}

impl BackdropRecipe {
    /// 由当前会话状态拼出配方。
    ///
    /// `dpi` 是任务栏所在显示器的 DPI；面板内缩与圆角都按 epx 换算成物理 px
    /// （[`BG_PANEL_INSET_EPX`] / [`BG_PANEL_RADIUS_EPX`] 现均为 0 → 铺满整个 host）。
    /// `cover_key` 是当前屏幕封面（淡入淡出结束后的 `cover_shown`）的指纹，
    /// 没有封面（或占位图）时传 0。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        width: u32,
        height: u32,
        dpi: u32,
        dark: bool,
        config: &BackgroundConfig,
        accent: Option<[u8; 3]>,
        cover_key: u64,
    ) -> Self {
        Self {
            width,
            height,
            inset_px: px_from_epx(BG_PANEL_INSET_EPX, dpi).max(0),
            radius_px: px_from_epx(BG_PANEL_RADIUS_EPX, dpi).max(0),
            dark,
            style: config.style,
            accent,
            strength_percent: config.strength,
            texture_opacity_percent: config.texture_opacity,
            base_layer: config.base_layer,
            cover_texture: config.cover_texture,
            cover_key,
        }
    }

    /// 转成 `meowody-core` 烘焙函数要的参数（按上者各字段一一对应）。
    pub fn params(&self) -> BackdropParams {
        BackdropParams {
            width: self.width,
            height: self.height,
            dark: self.dark,
            style: self.style,
            accent: self.accent,
            strength_percent: self.strength_percent,
            texture_opacity_percent: self.texture_opacity_percent,
            base_layer: self.base_layer,
            cover_texture: self.cover_texture,
            inset_px: self.inset_px,
            radius_px: self.radius_px,
        }
    }

    /// 纹理层此刻是否真的会画东西（开关开 + 浓度 > 0 + 有封面图源）。
    pub fn wants_texture(&self) -> bool {
        self.cover_texture
            && self.cover_key != 0
            && background_texture_alpha(self.strength_percent, self.texture_opacity_percent) > 0
    }

    /// 传给 `GpuContext::set_backdrop` 的内容键（同配方同键；永不为 0）。
    ///
    /// 0 在 `set_backdrop` 里是「强制上传」的约定，所以把恰好哈希成 0 的情况改写成 1。
    pub fn key(&self) -> u64 {
        let mut h = DefaultHasher::new();
        self.width.hash(&mut h);
        self.height.hash(&mut h);
        self.inset_px.hash(&mut h);
        self.radius_px.hash(&mut h);
        self.dark.hash(&mut h);
        (self.style as u8).hash(&mut h);
        self.accent.hash(&mut h);
        self.strength_percent.hash(&mut h);
        self.texture_opacity_percent.hash(&mut h);
        self.base_layer.hash(&mut h);
        self.cover_texture.hash(&mut h);
        self.cover_key.hash(&mut h);
        match h.finish() {
            0 => 1,
            k => k,
        }
    }
}

/// 烘焙缓存：记住上一次烘焙用的配方与像素，以及「GPU 上是否已经有这份纹理」。
///
/// 会话层在每次 `tick` 里调 [`needs_bake`](Self::needs_bake)：配方没变就什么都不做；
/// 变了才 [`store`](Self::store) 新像素并重新上传。GPU 设备重建（独占全屏 / 驱动重置 /
/// DPI 变化）后像素仍在，只需 [`forget_upload`](Self::forget_upload) 让下一次重传。
#[derive(Debug, Default)]
pub struct BackdropCache {
    recipe: Option<BackdropRecipe>,
    pixels: Vec<u8>,
    uploaded: bool,
}

impl BackdropCache {
    /// 这份配方是否需要（重新）烘焙。
    pub fn needs_bake(&self, recipe: &BackdropRecipe) -> bool {
        self.recipe.as_ref() != Some(recipe) || self.pixels.is_empty()
    }

    /// 记下一次烘焙结果（`uploaded` 回到 false，等上传）。
    pub fn store(&mut self, recipe: BackdropRecipe, pixels: Vec<u8>) {
        self.recipe = Some(recipe);
        self.pixels = pixels;
        self.uploaded = false;
    }

    /// 上次烘焙的像素（预乘 RGBA，`width * height * 4`）。
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// GPU 上是否已挂上这份像素。
    pub fn uploaded(&self) -> bool {
        self.uploaded
    }

    /// 标记已上传。
    pub fn mark_uploaded(&mut self) {
        self.uploaded = true;
    }

    /// GPU 设备重建后调用：像素保留，但必须重传。
    pub fn forget_upload(&mut self) {
        self.uploaded = false;
    }
}

/// 共存提示的完整文案。`tools` 是已识别的任务栏染色工具显示名；空 = 没检测到，不提示。
pub fn coexist_hint_message(tools: &[String]) -> Option<String> {
    if tools.is_empty() {
        return None;
    }
    Some(format!(
        "检测到任务栏染色工具：{}。\n\n喵律的「任务栏磨砂背景」与它会叠加显示；如果出现重影、颜色异常或闪烁，可以在设置里把「背景材质」切回「透明」，或关闭该工具的染色效果。\n\n此提示只出现一次。",
        tools.join("、")
    ))
}

/// 是否该弹「与任务栏染色工具共存」的提示。
///
/// 条件：背景材质是磨砂、之前没提示过、并且确实检测到了工具。
/// 提示后调用方必须把 `coexist_hint_shown` 记进配置（落盘），之后不再弹。
pub fn should_show_coexist_hint(material: BackgroundMaterial, already_shown: bool, tools: &[String]) -> bool {
    material == BackgroundMaterial::Frosted && !already_shown && !tools.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use meowody_core::appearance::MotionTier;
    use meowody_core::backdrop::backdrop_fade_frames_for;

    fn frosted_config() -> BackgroundConfig {
        BackgroundConfig {
            material: BackgroundMaterial::Frosted,
            ..BackgroundConfig::default()
        }
    }

    // ---- 淡入淡出 ----

    #[test]
    fn fade_in_takes_exactly_eight_frames_at_full_motion() {
        let mut fade = BackdropFade::default();
        assert_eq!(fade.level(), 0.0);
        assert!(!fade.visible());
        assert!(fade.animating(true));
        for i in 0..BG_FADE_FRAMES {
            assert!(fade.advance(true, BG_FADE_FRAMES), "第 {i} 帧应产生变化");
            let expected = (i + 1) as f32 / BG_FADE_FRAMES as f32;
            assert!(
                (fade.level() - expected).abs() < 1e-6,
                "第 {i} 帧 level={}",
                fade.level()
            );
            assert!(fade.visible());
        }
        assert_eq!(fade.level(), 1.0);
        assert!(!fade.animating(true));
        assert!(!fade.advance(true, BG_FADE_FRAMES), "到目标后不再产生变化");
        assert_eq!(fade.level(), 1.0);
    }

    #[test]
    fn fade_out_takes_exactly_eight_frames_and_reaches_zero() {
        let mut fade = BackdropFade::default();
        for _ in 0..BG_FADE_FRAMES {
            fade.advance(true, BG_FADE_FRAMES);
        }
        for i in 0..BG_FADE_FRAMES {
            assert!(fade.advance(false, BG_FADE_FRAMES));
            assert!((fade.level() - (BG_FADE_FRAMES - 1 - i) as f32 / BG_FADE_FRAMES as f32).abs() < 1e-6);
        }
        assert_eq!(fade.level(), 0.0);
        assert!(!fade.visible());
        assert!(!fade.animating(false));
        assert!(!fade.advance(false, BG_FADE_FRAMES));
    }

    #[test]
    fn fade_reverses_mid_way_without_overshoot() {
        let mut fade = BackdropFade::default();
        fade.advance(true, 8);
        fade.advance(true, 8); // 0.25
        assert!(fade.advance(false, 8)); // 0.125
        assert!((fade.level() - 0.125).abs() < 1e-6);
        for _ in 0..8 {
            fade.advance(false, 8);
        }
        assert_eq!(fade.level(), 0.0);
        // 反向再淡入，仍需要完整 8 帧。
        for _ in 0..7 {
            fade.advance(true, 8);
            assert!(fade.level() < 1.0);
        }
        fade.advance(true, 8);
        assert_eq!(fade.level(), 1.0);
    }

    #[test]
    fn fade_frames_follow_motion_tier() {
        assert_eq!(backdrop_fade_frames(MotionTier::Full), BG_FADE_FRAMES);
        assert_eq!(backdrop_fade_frames(MotionTier::Reduced), 1);
        assert_eq!(backdrop_fade_frames(MotionTier::Instant), 1);
        assert_eq!(BG_FADE_FRAMES, 8, "8 帧 @20 Hz = 400 ms");
        // 与 core 的通用算法一致（不另起炉灶）。
        for tier in [MotionTier::Full, MotionTier::Reduced, MotionTier::Instant] {
            assert_eq!(backdrop_fade_frames(tier), backdrop_fade_frames_for(tier));
        }
    }

    #[test]
    fn instant_motion_jumps_to_target_in_one_frame() {
        let mut fade = BackdropFade::default();
        assert!(fade.advance(true, 1));
        assert_eq!(fade.level(), 1.0, "关闭 / 减弱动效时背景变化立即到位");
        assert!(!fade.animating(true));
        assert!(!fade.advance(true, 1));
        assert!(fade.advance(false, 1));
        assert_eq!(fade.level(), 0.0);
        assert!(!fade.visible());
    }

    #[test]
    fn zero_frames_is_treated_as_one_without_panic() {
        let mut fade = BackdropFade::default();
        assert!(fade.advance(true, 0));
        assert_eq!(fade.level(), 1.0);
        assert!(fade.advance(false, 0));
        assert_eq!(fade.level(), 0.0);
    }

    // ---- 配方 / 缓存 ----

    #[test]
    fn recipe_covers_full_frame_at_any_dpi() {
        // 2026-12-19 用户反馈「背景没把整个 host 覆盖完全」：配方不再内缩、不留圆角，
        // 96 / 192 dpi 都必须是 (0, 0)，否则四周会漏出任务栏底色。
        let cfg = frosted_config();
        let at_96 = BackdropRecipe::new(1600, 96, 96, true, &cfg, None, 0);
        assert_eq!(at_96.inset_px, 0, "96dpi 必须铺满整帧（无内缩）");
        assert_eq!(at_96.radius_px, 0, "96dpi 必须铺满整帧（无圆角）");
        let at_192 = BackdropRecipe::new(3200, 192, 192, true, &cfg, None, 0);
        assert_eq!(at_192.inset_px, 0, "192dpi 必须铺满整帧（无内缩）");
        assert_eq!(at_192.radius_px, 0, "192dpi 必须铺满整帧（无圆角）");
        let p = at_96.params();
        assert_eq!((p.width, p.height, p.dark), (1600, 96, true));
        assert_eq!((p.inset_px, p.radius_px), (0, 0));
        assert_eq!(p.style, cfg.style);
        assert_eq!(p.strength_percent, cfg.strength);
        assert_eq!(p.texture_opacity_percent, cfg.texture_opacity);
        assert_eq!((p.base_layer, p.cover_texture), (cfg.base_layer, cfg.cover_texture));
    }

    #[test]
    fn recipe_key_is_stable_nonzero_and_sensitive_to_every_field() {
        let cfg = frosted_config();
        let base = BackdropRecipe::new(1600, 96, 96, true, &cfg, Some([200, 30, 40]), 0xABCD);
        assert_eq!(base.key(), base.key(), "同配方必须同键");
        assert_ne!(base.key(), 0);

        let mut other = base;
        other.width += 1;
        assert_ne!(other.key(), base.key());
        let mut other = base;
        other.height += 1;
        assert_ne!(other.key(), base.key());
        let mut other = base;
        other.dark = !other.dark;
        assert_ne!(other.key(), base.key());
        let mut other = base;
        other.style = BackgroundStyle::Cool;
        assert_ne!(other.key(), base.key());
        let mut other = base;
        other.accent = Some([200, 30, 41]);
        assert_ne!(other.key(), base.key());
        let mut other = base;
        other.accent = None;
        assert_ne!(other.key(), base.key());
        let mut other = base;
        other.strength_percent -= 1;
        assert_ne!(other.key(), base.key());
        let mut other = base;
        other.texture_opacity_percent -= 1;
        assert_ne!(other.key(), base.key());
        let mut other = base;
        other.base_layer = !other.base_layer;
        assert_ne!(other.key(), base.key());
        let mut other = base;
        other.cover_texture = !other.cover_texture;
        assert_ne!(other.key(), base.key());
        let mut other = base;
        other.cover_key ^= 1;
        assert_ne!(other.key(), base.key());
        // 铺满整帧后配方不再含 DPI 相关几何（内缩 / 圆角恒为 0；宽高已由调用方按物理 px 传），
        // 所以同一尺寸换 DPI 配方键不变、不触发重烤。
        assert_eq!(
            BackdropRecipe::new(1600, 96, 96, true, &cfg, Some([200, 30, 40]), 0xABCD).key(),
            BackdropRecipe::new(1600, 96, 192, true, &cfg, Some([200, 30, 40]), 0xABCD).key()
        );
    }

    #[test]
    fn cache_only_rebakes_when_recipe_changes_or_pixels_missing() {
        let cfg = frosted_config();
        let r1 = BackdropRecipe::new(800, 96, 96, true, &cfg, None, 0);
        let mut cache = BackdropCache::default();
        assert!(cache.needs_bake(&r1), "空缓存必须烘");
        assert!(!cache.uploaded());

        cache.store(r1, vec![1, 2, 3, 4]);
        assert!(!cache.needs_bake(&r1), "同配方不重烤");
        assert_eq!(cache.pixels(), &[1, 2, 3, 4]);
        assert!(!cache.uploaded(), "刚 store 完还没上传");
        cache.mark_uploaded();
        assert!(cache.uploaded());
        assert!(!cache.needs_bake(&r1), "上传后同配方仍不重烤");

        let r2 = BackdropRecipe::new(800, 96, 96, false, &cfg, None, 0);
        assert!(cache.needs_bake(&r2), "明暗变了必须重烤");

        cache.forget_upload();
        assert!(!cache.uploaded());
        assert!(!cache.needs_bake(&r1), "GPU 重建后像素还在，只需重传不必重烤");
        assert_eq!(cache.recipe.as_ref(), Some(&r1));
    }

    #[test]
    fn cache_rebakes_when_pixels_empty() {
        let cfg = frosted_config();
        let r = BackdropRecipe::new(800, 96, 96, true, &cfg, None, 0);
        let mut cache = BackdropCache::default();
        cache.store(r, Vec::new());
        assert!(cache.needs_bake(&r), "空像素不能当作已烘好");
    }

    #[test]
    fn wants_texture_requires_switch_opacity_and_source() {
        let mut cfg = frosted_config();
        cfg.cover_texture = false;
        assert!(!BackdropRecipe::new(800, 96, 96, true, &cfg, None, 7).wants_texture());
        cfg.cover_texture = true;
        assert!(BackdropRecipe::new(800, 96, 96, true, &cfg, None, 7).wants_texture());
        assert!(
            !BackdropRecipe::new(800, 96, 96, true, &cfg, None, 0).wants_texture(),
            "没图源"
        );
        cfg.texture_opacity = 0;
        assert!(!BackdropRecipe::new(800, 96, 96, true, &cfg, None, 7).wants_texture());
        cfg.texture_opacity = 100;
        cfg.strength = 0;
        assert!(!BackdropRecipe::new(800, 96, 96, true, &cfg, None, 7).wants_texture());
    }

    // ---- 与任务栏染色工具共存的一次性提示 ----

    #[test]
    fn no_coexist_hint_without_tools() {
        assert_eq!(coexist_hint_message(&[]), None);
        assert!(!should_show_coexist_hint(BackgroundMaterial::Frosted, false, &[]));
    }

    #[test]
    fn coexist_hint_message_names_every_tool() {
        let tools = vec!["TranslucentTB".to_string(), "StartAllBack".to_string()];
        let msg = coexist_hint_message(&tools).expect("有工具就必须有文案");
        assert!(msg.contains("TranslucentTB"));
        assert!(msg.contains("StartAllBack"));
        assert!(msg.contains("透明"), "文案必须给出回退到透明的办法");
        assert!(msg.contains("只出现一次"));
    }

    #[test]
    fn coexist_hint_only_for_frosted_and_only_once() {
        let tools = vec!["TranslucentTB".to_string()];
        assert!(should_show_coexist_hint(BackgroundMaterial::Frosted, false, &tools));
        assert!(
            !should_show_coexist_hint(BackgroundMaterial::Frosted, true, &tools),
            "提示过一次不再弹"
        );
        assert!(
            !should_show_coexist_hint(BackgroundMaterial::Transparent, false, &tools),
            "透明材质不提示"
        );
    }

    #[test]
    fn coexist_hint_title_is_non_empty_and_product_named() {
        assert!(BACKDROP_COEXIST_HINT_TITLE.contains("喵律"));
        assert!(!coexist_hint_message(&["A".to_string()]).unwrap().trim().is_empty());
    }
}
