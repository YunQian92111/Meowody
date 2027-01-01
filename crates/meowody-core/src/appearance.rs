// SPDX-License-Identifier: GPL-3.0-only
//! 视觉判断的**无状态 Policy 层**（UI 美化方案 P0-3）。
//!
//! # 为什么要有这一层
//!
//! 从 AFMediaBar 借鉴到的一条工程纪律：**所有「看起来应该是什么样」的判断都提取成
//! 不碰窗口、不读设置、不持有计时器的纯函数**。这与本 crate「无 IO、可单测」的传统同构
//! （`config.rs` 明确禁止 IO，`units.rs` 的 EPX 体系、`sizing.rs` 的 `level_fitting`
//! 都是这个思路的产物）。
//!
//! 收益：美化从此可以「改常量 → 跑 `cargo test`」验证，不必每次真机截图。
//!
//! # 颜色约定
//!
//! [`Rgba`] 是**非预乘**的 8 位 sRGB，与 `meowody_render::Rgba8` 同构（渲染层在
//! push 图元时才预乘，见 `scene.rs` 的 `premultiplied_f32`）。派生与混合都在 sRGB
//! 数值空间做 —— 设计稿给的就是 sRGB 色值，只有「状态跃迁的逐帧插值」才需要在预乘空间
//! 做（见 `meowody_render::Scene::scale_premultiplied`）。
//!
//! # 与需求的关系
//!
//! 本模块不改任何 AC 判据：它只提供「怎么从已有前景/强调色派生出悬停、按下、弱底等
//! 颜色」以及「圆角、羽化、动效帧数」的取值表。主题本身（`meowody_render::Theme`）
//! 仍是唯一的成表来源。

/// 8 位非预乘 sRGB 颜色。
///
/// 与 `meowody_render::Rgba8` 字段同构，渲染层负责转换（core 不依赖 render）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub const BLACK: Self = Self::rgb(0, 0, 0);
    pub const WHITE: Self = Self::rgb(255, 255, 255);

    /// 只换 alpha，**RGB 不动**（悬停/弱底都是「同色不同透明度」）。
    pub const fn with_alpha(self, a: u8) -> Self {
        Self {
            r: self.r,
            g: self.g,
            b: self.b,
            a,
        }
    }

    /// 朝 `other` 混 `t`（0..=1），逐通道在 sRGB 数值空间线性插值，alpha 同步插值。
    ///
    /// v2.1 U12：非有限 `t`（NaN/±∞）一律按 `0` 处理返回 `self`，与
    /// `meowody_render::Rgba8::mix` 的 NaN 守卫保持完全一致。
    pub fn mix(self, other: Self, t: f32) -> Self {
        let t = if t.is_finite() { t.clamp(0.0, 1.0) } else { 0.0 };
        let lerp = |a: u8, b: u8| -> u8 { (a as f32 + (b as f32 - a as f32) * t).round().clamp(0.0, 255.0) as u8 };
        Self {
            r: lerp(self.r, other.r),
            g: lerp(self.g, other.g),
            b: lerp(self.b, other.b),
            a: lerp(self.a, other.a),
        }
    }

    /// WCAG 2.x 相对亮度。
    pub fn relative_luminance(self) -> f32 {
        let lin = |c: u8| -> f32 {
            let c = c as f32 / 255.0;
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(self.r) + 0.7152 * lin(self.g) + 0.0722 * lin(self.b)
    }
}

/// 两个颜色的 WCAG 对比度（1.0..=21.0）。
///
/// 图形元素（环、柱、描边）按 WCAG AA 的**图形**门槛 3.0 判，不按正文的 4.5。
///
/// ⚠️ **只看 RGB，完全忽略 alpha**。半透明色必须先过 [`composite_over`] 落到实际表面，
/// 再拿结果来判对比度 —— 否则 `rgba(0,0,0,150)` 会被当成纯黑算出 18:1，
/// 而它在屏幕上只是灰度 100 的浅灰字。
pub fn contrast_ratio(a: Rgba, b: Rgba) -> f32 {
    let (la, lb) = (a.relative_luminance(), b.relative_luminance());
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// 把带 alpha 的 `fg` 合成到**不透明** `bg` 上，返回不透明结果色。
///
/// # 为什么需要它
///
/// [`contrast_ratio`] 与 [`Rgba::relative_luminance`] 都只认 RGB、不看 alpha，
/// 而 meowody 的所有文字色都是半透明的（`Theme` 里全是 `a=230/160` 这类值）。
/// 直接拿半透明色去判对比度会严重高估 —— 实测 `rgba(0,0,0,150)` 在浅任务栏上
/// 只有灰度 100（对比 5.33:1），但按纯色判会得到 18.9:1。
///
/// 判据链路因此是：**名义色 → [`composite_over`] → [`contrast_ratio`]**。
/// 真机取证的数值（取笔画核心 p99）
/// 与本函数的名义合成结果吻合到 ±1，所以可以用它做回归。
pub fn composite_over(fg: Rgba, bg: Rgba) -> Rgba {
    let f = fg.a as f32 / 255.0;
    let ch = |c: u8, d: u8| -> u8 { (c as f32 * f + d as f32 * (1.0 - f)).round().clamp(0.0, 255.0) as u8 };
    Rgba::rgb(ch(fg.r, bg.r), ch(fg.g, bg.g), ch(fg.b, bg.b))
}

/// `fg` 落在 `bg` 上**实际可见**的对比度（先合成再判）。
///
/// 这是本模块所有对比度断言该用的入口；直接用 [`contrast_ratio`] 判半透明色是错的。
pub fn contrast_on(fg: Rgba, bg: Rgba) -> f32 {
    contrast_ratio(composite_over(fg, bg), bg)
}

// ---------------------------------------------------------------------------
// P0-1：悬停色板 —— 全部由**已解析的前景**派生，不写死白色
// ---------------------------------------------------------------------------

/// 悬停底板 alpha（AFMediaBar Surface 0.075）。
pub const HOVER_PLATE_ALPHA: u8 = 19;
/// 悬停描边 alpha（AFMediaBar Border 0.10）。
pub const HOVER_BORDER_ALPHA: u8 = 26;
/// 按下时底板 alpha（AFMediaBar ButtonPressed α0x38）。
pub const HOVER_PRESSED_ALPHA: u8 = 0x38;

/// 由前景色派生的悬停色板。
///
/// # 为什么不能叠固定白色
///
/// 浅色任务栏上叠白色直接看不见 —— 我们的浅色主题文字是黑的，叠白等于没叠。
/// 所以全部用**前景同色**、只改 alpha。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoverPalette {
    /// 悬停底板（同色，alpha [`HOVER_PLATE_ALPHA`]）。
    pub plate: Rgba,
    /// 悬停描边（同色，alpha [`HOVER_BORDER_ALPHA`]）。
    pub border: Rgba,
    /// 悬停时的图标色：前景 alpha 提满。
    pub icon_hover: Rgba,
    /// 按下时的底板（同色，alpha [`HOVER_PRESSED_ALPHA`]）。
    pub plate_pressed: Rgba,
}

impl HoverPalette {
    /// 从**已解析的前景色**派生。RGB 永远与前景一致，只有 alpha 变。
    pub fn from_foreground(foreground: Rgba) -> Self {
        Self::from_accent(foreground)
    }

    /// 从**任一强调色**派生同一套悬停色板（RGB 用该强调色，alpha 沿用悬停三档）。
    ///
    /// 默认的 [`Self::from_foreground`] 是它 foreground 特例，行为逐字节不变。
    pub fn from_accent(accent: Rgba) -> Self {
        Self {
            plate: accent.with_alpha(HOVER_PLATE_ALPHA),
            border: accent.with_alpha(HOVER_BORDER_ALPHA),
            icon_hover: accent.with_alpha(255),
            plate_pressed: accent.with_alpha(HOVER_PRESSED_ALPHA),
        }
    }
}

// ---------------------------------------------------------------------------
// P0-6：数值纪律表 —— 圆角跟尺寸走、羽化 ≤ 厚度/2、文字层级用不透明度
// ---------------------------------------------------------------------------

/// 频谱柱顶圆角的上限（Epx）。实际取 `min(柱宽/2, 本值)`。
pub const BAR_TOP_RADIUS_MAX_EPX: i32 = 3;
/// 悬停底板圆角（Epx，AFMediaBar 按钮档）。
pub const HOVER_PLATE_RADIUS_EPX: i32 = 4;
/// 设置窗口分组/卡片圆角（Epx，AFMediaBar 表面档）。
pub const CARD_RADIUS_EPX: i32 = 8;
/// 封面圆角半径相对短边的比例（用户 2026-12-14 从 0.14 调到 0.25）：
/// 0.25 是「明显圆角矩形」——四角圆润但仍看得出方形，不是圆盘。
/// 遮罩（`apply_round_rect_mask`）与暂停 scrim（`push_round_rect`）共用此值，
/// 两者必须一致，否则暂停时 scrim 会盖出封面之外的直角。
pub const COVER_CORNER_RATIO: f32 = 0.25;
/// 细元素的羽化带宽（Epx）。与 `scene.rs` 的 `ARC_FEATHER_PX = 1.0` 同值。
pub const FEATHER_EPX: f32 = 1.0;
/// 第三档文字（作词/作曲等元信息）相对主文字的 alpha 比。
pub const TEXT_TERTIARY_RATIO: f32 = 0.45;

/// 频谱柱顶圆角：半圆顶，但不超过 [`BAR_TOP_RADIUS_MAX_EPX`]。
///
/// 柱宽是浮点量出来的，所以入参用 Epx 整数；柱宽为 0/负时返回 0（不画圆角）。
pub fn bar_top_radius_epx(bar_width_epx: i32) -> i32 {
    (bar_width_epx / 2).clamp(0, BAR_TOP_RADIUS_MAX_EPX)
}

/// 羽化带宽（Px）：**不超过厚度的一半**。
///
/// 4 Px 的进度环配 1 Px 羽化正好；更细的元素（2 Px）羽化会被夹到 1 Px，
/// 再细就只能是 0 —— 羽化比元素还宽会把元素本身吃掉。
pub fn feather_px(thickness_px: f32) -> f32 {
    if thickness_px <= 0.0 {
        return 0.0;
    }
    FEATHER_EPX.min(thickness_px / 2.0)
}

/// 第三档文字色：主文字 alpha × [`TEXT_TERTIARY_RATIO`]，**RGB 不动**。
///
/// 主文字的 alpha 由 `theme.rs` 的测试钉在 0.85–0.95 区间，本函数只读它、不改它。
pub fn text_tertiary(primary: Rgba) -> Rgba {
    let a = (primary.a as f32 * TEXT_TERTIARY_RATIO).round().clamp(0.0, 255.0) as u8;
    primary.with_alpha(a)
}

// ---------------------------------------------------------------------------
// P1-2 / P1-3：强调色派生链 + 对比度兜底
// ---------------------------------------------------------------------------

/// hover 向主题反向混的比例。
pub const ACCENT_HOVER_MIX: f32 = 0.12;
/// pressed 向主题反向混的比例。
pub const ACCENT_PRESSED_MIX: f32 = 0.16;
/// tint（弱底）alpha（≈12%）。
pub const ACCENT_TINT_ALPHA: u8 = 31;
/// on-accent 的近黑候选（AFMediaBar 用 `#1C1C1C`）。
pub const ON_ACCENT_DARK: Rgba = Rgba::rgb(0x1C, 0x1C, 0x1C);
/// 图形元素的最低对比度（WCAG AA 图形档）。
pub const MIN_SURFACE_CONTRAST: f32 = 3.0;
/// 对比度兜底最多混多少（超过就违背「尊重原色」）。
pub const MAX_CONTRAST_MIX: f32 = 0.5;
/// 对比度兜底的步数。
pub const CONTRAST_STEPS: u32 = 10;
/// 深色代表表面（兜底判据用）。
pub const SURFACE_DARK: Rgba = Rgba::rgb(0x1A, 0x1A, 0x1E);
/// 浅色代表表面。
pub const SURFACE_LIGHT: Rgba = Rgba::rgb(0xF3, 0xF3, 0xF3);

/// 强调色的五支派生。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccentPalette {
    pub base: Rgba,
    /// 向主题**反向**混 12%（深色主题混白、浅色主题混黑）。
    pub hover: Rgba,
    /// 反向混 16%。
    pub pressed: Rgba,
    /// 弱底：原色 + alpha 31。
    pub tint: Rgba,
    /// 压在强调色上的文字：近黑与白里**对比度更高**的那一侧。
    pub on_accent: Rgba,
}

impl AccentPalette {
    /// 从一支原始色派生五支。
    ///
    /// `dark` 决定「反向」朝哪边：深色主题混白、浅色主题混黑，
    /// 这样 hover/pressed 在两个主题下都是「更明显」。
    pub fn derive(base: Rgba, dark: bool) -> Self {
        let opposite = if dark { Rgba::WHITE } else { Rgba::BLACK };
        let on_accent = if contrast_ratio(ON_ACCENT_DARK, base) >= contrast_ratio(Rgba::WHITE, base) {
            ON_ACCENT_DARK
        } else {
            Rgba::WHITE
        };
        Self {
            base,
            hover: base.mix(opposite, ACCENT_HOVER_MIX),
            pressed: base.mix(opposite, ACCENT_PRESSED_MIX),
            tint: base.with_alpha(ACCENT_TINT_ALPHA),
            on_accent,
        }
    }
}

/// 对比度兜底：把 `foreground` 朝**背景的反方向**混，直到与 `surface` 的对比度 ≥ `min_ratio`。
///
/// # 为什么只对「从像素里算出来的颜色」做
///
/// 系统色由 Windows 保证、自选色是用户自己挑的，擅自改会变成「选了这个颜色却显示另一个」。
/// 而封面主色完全可能与任务栏同色调 —— 压在相近背景上会让环、柱这类细元素看不见。
///
/// # 行为
///
/// - 已达标 ⇒ **原样返回**（不做任何改动）。
/// - 不达标 ⇒ 分 [`CONTRAST_STEPS`] 步朝反方向混，取**刚好达标**的最小改动。
/// - 混到 [`MAX_CONTRAST_MIX`] 仍不达标 ⇒ 返回上限那一档（不越界，避免把颜色改得面目全非）。
pub fn ensure_surface_contrast(foreground: Rgba, surface: Rgba, min_ratio: f32) -> Rgba {
    if contrast_ratio(foreground, surface) >= min_ratio {
        return foreground;
    }
    // 背景暗 ⇒ 前景往白混；背景亮 ⇒ 往黑混。
    let towards = if surface.relative_luminance() < 0.5 {
        Rgba::WHITE
    } else {
        Rgba::BLACK
    };
    for step in 1..=CONTRAST_STEPS {
        let t = MAX_CONTRAST_MIX * step as f32 / CONTRAST_STEPS as f32;
        let candidate = foreground.mix(towards, t);
        if contrast_ratio(candidate, surface) >= min_ratio {
            return candidate;
        }
    }
    foreground.mix(towards, MAX_CONTRAST_MIX)
}

// ---------------------------------------------------------------------------
// P1-4 / P1-5：动效帧数与能力分档
// ---------------------------------------------------------------------------

/// 主循环的出帧节拍（`SPECTRUM_HZ = 20` ⇒ 50 ms）。
pub const FRAME_MS: u64 = 50;
/// 系统偏好事件成串到达时的去抖窗口（AFMediaBar 180 ms）。
pub const THEME_DEBOUNCE_MS: u64 = 180;

/// 动效能力三档。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionTier {
    /// 全量：位移、生长、alpha 都有。
    Full,
    /// 降级：**保留 alpha 变化**，去掉位移与生长。
    Reduced,
    /// 零时长：不做过渡，但**仍要更新透明度**（否则会出现视觉断层）。
    Instant,
}

/// 哪一类状态跃迁（仅测试用的未接线通用表，见 `motion_plan`）。
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    /// 换歌 → 歌词/标题淡入 + 位移。
    TrackChange,
    /// 播放 ↔ 暂停。
    PlayPause,
    /// 深浅主题切换。
    ThemeSwitch,
    /// hover 进/出（移出**不做**动画，要跟手）。
    Hover,
}

/// 一段过渡该怎么播（仅测试用的未接线通用表）。
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MotionPlan {
    /// 帧数（50 ms/帧）。0 = 不做过渡。
    pub frames: u8,
    /// 是否允许位移。
    pub allow_offset: bool,
    /// 是否允许「生长」（从 0 长出来那一类）。
    pub allow_growth: bool,
}

/// 各档位下的过渡计划。
///
/// 帧数表按方案 P1-4：换歌 3 帧、播放/暂停 2 帧、主题 4 帧、hover 1 帧。
/// 20 Hz 下 120 ms 的动画只有 2–3 帧，做不出 AFMediaBar 那种 180 ms 平滑过渡 ——
/// 这是「跟手」而不是缺陷，不要为了凑时长去提高帧率（那会撞 CPU 预算）。
///
/// **v2.1 U12 标注：本函数目前未接线，故仅编译于测试（作帧数/能力表查询与单测）**。
/// 真正生效的是各效果自己的 `*_frames_for`（封面 / 暂停遮罩 / 背景）与
/// B4 起主题/场景过渡的 `color_transition_ms`（200/100/0ms 时钟采样）；
/// 未来接线前请先统一口径，不要把它直接喂给已有过渡状态机。
#[cfg(test)]
pub fn motion_plan(transition: Transition, tier: MotionTier) -> MotionPlan {
    let frames = match transition {
        Transition::TrackChange => 3,
        Transition::PlayPause => 2,
        Transition::ThemeSwitch => 4,
        Transition::Hover => 1,
    };
    match tier {
        MotionTier::Full => MotionPlan {
            frames,
            allow_offset: true,
            allow_growth: true,
        },
        // Reduced：alpha 照旧，位移与生长去掉。
        MotionTier::Reduced => MotionPlan {
            frames,
            allow_offset: false,
            allow_growth: false,
        },
        // Instant：零时长，但调用方仍要更新透明度。
        MotionTier::Instant => MotionPlan {
            frames: 0,
            allow_offset: false,
            allow_growth: false,
        },
    }
}

/// 换曲封面淡入在给定档位下的有效帧数（P1-10 接线）。
///
/// # 为什么要单独一个函数
///
/// `motion_plan` 的 `frames` 表与各效果实际常量**不一致**（它是一张未接线的通用表；
/// 封面实际常量是 [`crate`] 之外的 `COVER_FADE_FRAMES = 3`）。口径没统一之前，
/// 把 `MotionPlan.frames` 直接喂给效果会写错帧数。
/// 所以这里只按档位决定「做 / 不做 / 缩短」，帧数仍由效果自己的常量给。
///
/// - [`MotionTier::Full`]：原样 `base` 帧（交叉淡入）。
/// - [`MotionTier::Reduced`]：1 帧 —— 保留「变」这个信息（不跳变），去掉过程。
/// - [`MotionTier::Instant`]：0 帧 —— 直接换图，不做过渡。
///
/// AC-NF2.3：换曲封面必须在 1 帧内可见，`Reduced` 的 1 帧仍满足。
pub fn cover_fade_frames_for(tier: MotionTier, base: u32) -> u32 {
    match tier {
        MotionTier::Full => base,
        MotionTier::Reduced => base.min(1),
        MotionTier::Instant => 0,
    }
}

/// 主题明暗与场景切换的短过渡时长（v2.1 B4 / §2.2 表）。
///
/// - `Full`：200ms（20 Hz 下 4 帧）颜色/层叠交叉；
/// - `Reduced`：100ms（20 Hz 下 2 帧）纯颜色/alpha 交叉，无位移；
/// - `Instant`：0（直接终值）。
pub const THEME_FADE_FULL_MS: u64 = 200;
pub const THEME_FADE_REDUCED_MS: u64 = 100;

pub fn color_transition_ms(tier: MotionTier) -> u64 {
    match tier {
        MotionTier::Full => THEME_FADE_FULL_MS,
        MotionTier::Reduced => THEME_FADE_REDUCED_MS,
        MotionTier::Instant => 0,
    }
}

/// 暂停遮罩在给定档位下的有效淡入/淡出帧数（P1-10 接线）。
///
/// - [`MotionTier::Full`]：原样 `base` 帧。
/// - [`MotionTier::Reduced`]：1 帧 —— 遮罩**仍然出现**（它是信息，不是装饰），
///   只是不做渐变过程。高对比/减少动效下用户仍需知道「已暂停」。
/// - [`MotionTier::Instant`]：1 帧 —— 同上，但不能是 0（0 会让遮罩永远画不出来）。
///
/// # 为什么 Instant 不是 0
///
/// `motion_plan` 对 `Instant` 一律给 0 帧，但那是给**装饰性**过渡定的。
/// 遮罩承载「暂停」这个状态信息，压到 0 帧会让状态机永远停在 `FadingIn`，
/// 浓度到不了 `SCRIM_ALPHA` —— 这是视觉断层，正是 [`MotionTier::Instant`]
/// 文档里那句「仍要更新透明度」要防的事。
pub fn scrim_fade_frames_for(tier: MotionTier, base: u32) -> u32 {
    match tier {
        MotionTier::Full => base,
        MotionTier::Reduced | MotionTier::Instant => base.min(1),
    }
}

/// 频谱柱在给定档位下的静止 alpha（P1-10 接线）。
///
/// - 有 `base` 随电平淡淡变化的 [`MotionTier::Full`] / [`MotionTier::Reduced`]：
///   `Reduced` 下用户要求减少动效，柱体**随电平变亮变暗**本身是一种闪烁，
///   因此抬到满 alpha（不随电平变）—— 这符合 AFMediaBar 的 reduce-motion 策略。
/// - [`MotionTier::Instant`]：同样满 alpha。
///
/// 入参 `base` 是效果自己的基线（[`BAR_BASE_ALPHA`]），这里只做「要不要抬」。
pub fn bar_base_alpha_for(tier: MotionTier, base: u8) -> u8 {
    match tier {
        MotionTier::Full => base,
        MotionTier::Reduced | MotionTier::Instant => BAR_FULL_ALPHA,
    }
}
/// 峰值帽在给定档位下是否绘制（P1-10 接线）。
///
/// 峰值帽的意义是「记住刚才最高点」，它在柱体落下时制造一段**持续的相对运动**，
/// 正是减少动效要抑制的那类效果。`Full` 画，其余两档不画。
pub fn peak_cap_enabled_for(tier: MotionTier) -> bool {
    matches!(tier, MotionTier::Full)
}

/// 动效能力分档的判定（一次性）。
///
/// 判定源：GPU 是否可用 / 曾丢失（`session.rs` 的 `gpu_lost` + `device_watch.rs`）、
/// 系统是否要求减少动效、系统是否开启高对比度（`meowody_win::is_high_contrast`）。
///
/// # P1-10：高对比度作为第四判定源
///
/// 高对比度下颜色与动效都会交系统接管，我们不该再做颜色过渡与位移/生长，
/// 因此至少降到 [`MotionTier::Reduced`]（GPU 本身不可用时仍是 `Instant`）。
/// core 层不读系统，布尔由 app 层传入（保持 core 无 IO）。
pub fn motion_tier_for(
    gpu_ok: bool,
    gpu_ever_lost: bool,
    system_reduced_motion: bool,
    high_contrast: bool,
) -> MotionTier {
    if !gpu_ok {
        return MotionTier::Instant;
    }
    if gpu_ever_lost || system_reduced_motion || high_contrast {
        return MotionTier::Reduced;
    }
    MotionTier::Full
}

// ---------------------------------------------------------------------------
// 强调色（2026-12-12 用户裁决回退为**白色系**）+ 歌词三档墨色
// ---------------------------------------------------------------------------

/// **半透明任务栏的合成后表面**（实测灰度 ≈105）。
///
/// # 为什么不能用 [`SURFACE_DARK`]
///
/// `SURFACE_DARK` 是 `0x1A1A1E`（灰度 26），那是**不透明面板**的底色。
/// 而 meowody 的 host 浮在 Windows 11 任务栏上，任务栏本身半透明、底下是壁纸，
/// 实测合成后落在灰度 ≈105（取证：`visual_audit.py` 对真机截图取纯底区中位数）。
///
/// 拿 26 去判对比度会得出 9.9:1 ⇒ [`ensure_surface_contrast`] 认为「已达标」原样返回，
/// 而真实屏幕上只有 3.15:1 —— **静默失效**。凡是给任务栏上元素算对比度，一律用这个常量。
pub const TASKBAR_TRANSLUCENT_DARK: Rgba = Rgba::rgb(0x69, 0x69, 0x69);

/// 深色任务栏的图形强调色（进度环 / 频谱 / hover 底板 / 歌词已唱档）。
///
/// **纯白**（用户 2026-12-12 裁决：粉色看腻了，调回白色）。
///
/// 历史：曾按「强调色派」定过淡粉 `#F5D5DE`（对比度、层级都是算过的），
/// 观感裁决回退。架构不变 —— 这里仍叫强调色、仍走 `accent_for` 单点，
/// 将来换色只动这两个常量。层级**不再靠色相**，全靠 alpha 阶梯
/// （lit 255 / rest / next 三档 alpha，当前取值见 [`lyric_ink`] 上方的
/// `LYRIC_*_ALPHA_*` 常量：批次 7 起深底 204/173、浅底 204/179），
/// 而「rest 与 next 必须是两个不同值」这条是上一轮修掉的真缺陷，保留。
/// 白色 vs [`TASKBAR_TRANSLUCENT_DARK`] 对比度 4.83:1，图形档 3.0 有余量。
///
/// 历史注记：淡粉时期曾因「候选比 rest 档还暗 ⇒ 层级倒挂」否掉过 `#E9B7C4`，
/// 换成 `#F5D5DE`。回退白色后该问题不存在（白是深底上最亮的颜色）。
pub const ACCENT_DARK: Rgba = Rgba::rgb(0xFF, 0xFF, 0xFF);

/// 浅色任务栏的图形强调色：**近黑**（与 `ON_ACCENT_DARK` 同值，浅底上的「白」）。
/// 纯色对比度极高；实际观感由调用点的 alpha 决定（环 235/255、柱 140~255）。
pub const ACCENT_LIGHT: Rgba = Rgba::rgb(0x1C, 0x1C, 0x1C);

/// 歌词一行的三档墨色。
///
/// # 为什么 rest 与 next 必须是两个不同的 alpha（真机缺陷结论）
///
/// 修复前 `build_lyrics` 里「有逐字时的未唱当前行」与「下一行」用的是
/// **同一个常量** `theme.text_secondary`（旧 `session.rs:3342`）——
/// 两档在屏幕上压根同值，整块歌词灰蒙蒙没有主次。
/// （曾归因于「18px 抗锯齿吃掉 alpha 差」，实测已唱 241 = 名义 a230 的理论值 240，
/// 说明核心像素达标，问题不在抗锯齿，在于没给差。）
///
/// 修复：lit/rest/next 分三档 alpha（定档时 255 / 180 / 150；
/// 批次 7 起 rest/next 调亮为 204 / 173，见下方常量）。
/// 2026-12-12 用户裁决把「已唱」从淡粉回退成白色后，**alpha 阶梯成为唯一维度**，
/// 所以「rest ≠ next」由 `ink_has_luminance_ladder_and_is_neutral` 钉死。
///
/// # 三档的取值目标（合成后实测灰度，深色任务栏）
///
/// 下表为 2026-12-12 定档时（a180 / a150）的实测；批次 7 起 rest/next
/// 调亮为 a204 / a173（见常量），合成灰度随之更高，阶梯关系不变。
///
/// | 档 | 定档时来源 | 合成灰度 | 对比度 |
/// |---|---|---|---|
/// | [`LyricInk::lit`] | 白 a255 | 255 | 4.83:1 |
/// | [`LyricInk::rest`] | 白 a180 | 211 | 3.66:1 |
/// | [`LyricInk::next`] | 白 a150 | 193 | 3.06:1 |
///
/// 浅色任务栏方向相反（中性色是黑），数值见 [`lyric_ink`] 的测试。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LyricInk {
    /// 已唱部分（当前行内，逐字擦亮推进到这里）。
    pub lit: Rgba,
    /// 未唱部分（当前行内，还没唱到）。
    pub rest: Rgba,
    /// 下一行（静态预告，不参与擦亮）。
    pub next: Rgba,
    /// **没有逐字数据时**当前行的颜色。
    ///
    /// 没有 YRC 就没有「已唱/未唱」之分，整行该用同一个颜色，而且要比
    /// [`LyricInk::rest`] 更亮 —— 否则当前行与下一行的亮度差只剩
    /// `rest − next`（18 级），「正在唱的这行」不够突出。
    /// 取中性色满 alpha 附近（与旧 `text_primary` 同值，保持 v0.3 观感不劣化）。
    pub plain: Rgba,
}

/// 无逐字时当前行的 alpha（批次 6：当前行 100% 亮）。
pub const LYRIC_PLAIN_ALPHA: u8 = 255;

/// 未唱档的 alpha（**深浅主题不同**，见 [`lyric_ink`]）。
///
/// 深色底用白做中性色、浅色底用黑，两者的亮度起点相反：
/// 浅底上若沿用高 alpha，黑字合成后会比已唱档（近黑）**更突出** ⇒ 层级倒挂。
/// 所以浅色主题要把中性档整体调淡，给强调色让出「最显眼」的位置。
///
/// 批次 6（歌词海报）：当前行 100% / 下一行 65–70%；未唱档（逐字卡拉 OK 的
/// 底色）取 80% —— 它只在卡拉 OK 逐字擦亮时出现，行级基线的「当前行 100%」
/// 由 [`LYRIC_PLAIN_ALPHA`] 承担，未唱部分留 80% 让已唱强调色仍然最显眼。
pub const LYRIC_REST_ALPHA_DARK: u8 = 204;
/// 下一行档的 alpha（深色主题；批次 6：68%）。
pub const LYRIC_NEXT_ALPHA_DARK: u8 = 173;
/// 未唱档的 alpha（浅色主题；批次 6：80%）。
pub const LYRIC_REST_ALPHA_LIGHT: u8 = 204;
/// 下一行档的 alpha（浅色主题；批次 6：70%）。
pub const LYRIC_NEXT_ALPHA_LIGHT: u8 = 179;

/// 按主题派生三档墨色。
///
/// `dark` 同时决定三件事：中性色朝哪边（深底白字、浅底黑字）、
/// 强调色取 [`ACCENT_DARK`] 还是 [`ACCENT_LIGHT`]、以及中性档的 alpha 组。
pub fn lyric_ink(dark: bool) -> LyricInk {
    let (neutral, rest_a, next_a) = if dark {
        (Rgba::WHITE, LYRIC_REST_ALPHA_DARK, LYRIC_NEXT_ALPHA_DARK)
    } else {
        (Rgba::BLACK, LYRIC_REST_ALPHA_LIGHT, LYRIC_NEXT_ALPHA_LIGHT)
    };
    LyricInk {
        // 已唱用强调色且**满 alpha**：它的突出靠色相，再叠 alpha 只会削弱。
        lit: accent_for(dark),
        rest: neutral.with_alpha(rest_a),
        next: neutral.with_alpha(next_a),
        plain: neutral.with_alpha(LYRIC_PLAIN_ALPHA),
    }
}

/// 频谱柱**静止时**的 alpha（AFMediaBar `BarBaseOpacity = 0.55`）。
pub const BAR_BASE_ALPHA: u8 = 140;
/// 频谱柱**满电平**时的 alpha（AFMediaBar 的 `base + (1-base)×level`，即 1.0）。
pub const BAR_FULL_ALPHA: u8 = 255;

/// 频谱柱随电平的 alpha：`base + (full − base) × level`。
///
/// # 为什么要随电平变
///
/// 静止时半透明、响起来变实心 —— 同一排柱子就有了「呼吸」的层次，
/// 而不是 14 根一样重的白方块。这是 AFMediaBar
/// `SpectrumVisualThemePolicy::ResolveBarOpacity` 的做法。
///
/// # 只动 alpha、不动色相
///
/// 用户裁决「频谱柱暂不染色」（§7 裁决②），
/// 所以这里改的是**不透明度**，色相仍由调用方给（本轮用强调色，属于
/// 「强调色派」已批准的图形元素范围）。
///
/// `level` 会被夹到 `0..=1`；非有限值按 0 处理（宁可不画也不画成花屏）。
pub fn bar_alpha(level: f32) -> u8 {
    bar_alpha_with_base(level, BAR_BASE_ALPHA)
}

/// [`bar_alpha`] 的显式基线版：`base + (full − base) × level`。
///
/// P1-10 接线需要按动效档换基线（降级档把基线抬到满 alpha，消除随电平闪烁），
/// 抽出基线参数让调用方不必复制 [`bar_alpha`] 的内部逻辑。
pub fn bar_alpha_with_base(level: f32, base: u8) -> u8 {
    // 只有 NaN 才当「无数据」归零；±INF 交给 clamp 饱和（+INF ⇒ 满幅，−INF ⇒ 静止）。
    // 写成 `if level.is_finite()` 会把 +INF 也归零 —— 语义错：电平爆表不等于没声音。
    let l = if level.is_nan() { 0.0 } else { level.clamp(0.0, 1.0) };
    (base as f32 + (BAR_FULL_ALPHA - base) as f32 * l)
        .round()
        .clamp(0.0, 255.0) as u8
}

/// 当前主题该用的图形强调色。
pub const fn accent_for(dark: bool) -> Rgba {
    if dark { ACCENT_DARK } else { ACCENT_LIGHT }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- 颜色基元 ----

    #[test]
    fn with_alpha_keeps_rgb() {
        let c = Rgba::new(10, 20, 30, 200);
        let d = c.with_alpha(19);
        assert_eq!((d.r, d.g, d.b), (10, 20, 30), "只换 alpha，RGB 必须不动");
        assert_eq!(d.a, 19);
    }

    #[test]
    fn mix_endpoints_are_exact() {
        let a = Rgba::rgb(0, 0, 0);
        let b = Rgba::rgb(255, 255, 255);
        assert_eq!(a.mix(b, 0.0), a);
        assert_eq!(a.mix(b, 1.0), b);
        // 中点：四舍五入到 128（127.5 → 128）
        assert_eq!(a.mix(b, 0.5).r, 128);
    }

    #[test]
    fn mix_clamps_out_of_range_t() {
        let a = Rgba::rgb(0, 0, 0);
        let b = Rgba::rgb(255, 255, 255);
        assert_eq!(a.mix(b, -1.0), a, "负 t 必须夹到 0");
        assert_eq!(a.mix(b, 2.0), b, "t > 1 必须夹到 1");
    }

    #[test]
    fn contrast_black_white_is_21_and_self_is_1() {
        let ratio = contrast_ratio(Rgba::BLACK, Rgba::WHITE);
        assert!((ratio - 21.0).abs() < 0.01, "黑白对比度应约 21，实际 {ratio}");
        assert!((contrast_ratio(Rgba::WHITE, Rgba::WHITE) - 1.0).abs() < 1e-6);
        // 对称
        assert!((contrast_ratio(Rgba::WHITE, Rgba::BLACK) - ratio).abs() < 1e-6);
    }

    // ---- P0-1 悬停色板 ----

    #[test]
    fn hover_palette_is_same_hue_as_foreground() {
        // 前景**必须不是白色**：第一版这条测试用白前景，于是「底板写死成白色」照样绿
        // （证伪时抓到的假测试）。用黑与一个彩色各跑一遍。
        for fg in [Rgba::new(0, 0, 0, 230), Rgba::new(200, 60, 60, 230)] {
            let p = HoverPalette::from_foreground(fg);
            for c in [p.plate, p.border, p.icon_hover, p.plate_pressed] {
                assert_eq!(
                    (c.r, c.g, c.b),
                    (fg.r, fg.g, fg.b),
                    "悬停色板必须与前景同色（前景 {fg:?}）"
                );
            }
        }
    }

    #[test]
    fn hover_plate_is_visible_on_both_themes() {
        // 浅色主题前景是黑的 —— 叠固定白色会看不见，所以必须同色派生。
        for fg in [Rgba::new(255, 255, 255, 230), Rgba::new(0, 0, 0, 230)] {
            let p = HoverPalette::from_foreground(fg);
            assert!(p.plate.a > 0, "悬停底板 alpha 必须 > 0（否则浅色主题下等于没画）");
            assert_eq!(
                (p.plate.r, p.plate.g, p.plate.b),
                (fg.r, fg.g, fg.b),
                "底板必须是前景同色（黑前景配白底板在浅色任务栏上看不见）"
            );
            assert!(p.border.a > p.plate.a, "描边应比底板更实");
            assert_eq!(p.icon_hover.a, 255, "悬停时图标 alpha 提满");
            assert!(p.plate_pressed.a > p.plate.a, "按下应比悬停更实");
        }
    }

    // ---- P0-6 数值纪律 ----

    #[test]
    fn bar_top_radius_is_half_width_capped() {
        assert_eq!(bar_top_radius_epx(6), 3, "6 Epx 柱宽 ⇒ 半圆顶 3");
        assert_eq!(bar_top_radius_epx(4), 2);
        assert_eq!(bar_top_radius_epx(20), BAR_TOP_RADIUS_MAX_EPX, "宽柱也只到上限 3");
        assert_eq!(bar_top_radius_epx(0), 0, "退化柱宽不能出负数");
        assert_eq!(bar_top_radius_epx(-4), 0);
    }

    #[test]
    fn feather_never_exceeds_half_thickness() {
        assert!((feather_px(4.0) - 1.0).abs() < 1e-6, "4 Px 环配 1 Px 羽化");
        assert!((feather_px(2.0) - 1.0).abs() < 1e-6);
        assert!((feather_px(1.0) - 0.5).abs() < 1e-6, "1 Px 元素羽化只能 0.5");
        assert_eq!(feather_px(0.0), 0.0);
        assert_eq!(feather_px(-1.0), 0.0, "负厚度不能出负羽化");
    }

    #[test]
    fn text_tertiary_scales_alpha_only() {
        // 同样不能用白前景：白前景下「RGB 换成白」与「RGB 不动」不可区分。
        let primary = Rgba::new(200, 60, 60, 230);
        let t = text_tertiary(primary);
        assert_eq!((t.r, t.g, t.b), (primary.r, primary.g, primary.b));
        assert_eq!(t.a, (230.0_f32 * TEXT_TERTIARY_RATIO).round() as u8);
        assert!(t.a < primary.a, "第三档必须比主文字更淡");
        // 主文字本身不许被动到
        assert_eq!(primary.a, 230);
    }

    // ---- P1-2 强调色派生 ----

    #[test]
    fn accent_hover_and_pressed_move_towards_opposite() {
        let base = Rgba::rgb(200, 60, 60);
        let dark = AccentPalette::derive(base, true);
        // 深色主题 ⇒ 混白 ⇒ 变亮
        assert!(dark.hover.r >= base.r && dark.hover.g > base.g, "深色主题 hover 应更亮");
        assert!(dark.pressed.g > dark.hover.g, "pressed 混得比 hover 多");
        let light = AccentPalette::derive(base, false);
        // 浅色主题 ⇒ 混黑 ⇒ 变暗
        assert!(light.hover.r < base.r, "浅色主题 hover 应更暗");
        assert!(light.pressed.r < light.hover.r, "pressed 比 hover 更暗");
    }

    #[test]
    fn accent_tint_keeps_rgb_and_uses_fixed_alpha() {
        let base = Rgba::rgb(10, 120, 200);
        let p = AccentPalette::derive(base, true);
        assert_eq!((p.tint.r, p.tint.g, p.tint.b), (base.r, base.g, base.b));
        assert_eq!(p.tint.a, ACCENT_TINT_ALPHA);
    }

    #[test]
    fn on_accent_picks_the_higher_contrast_side() {
        // 亮强调色 ⇒ 压深色字
        let bright = AccentPalette::derive(Rgba::rgb(250, 220, 60), true);
        assert_eq!(bright.on_accent, ON_ACCENT_DARK);
        // 暗强调色 ⇒ 压白字
        let dark = AccentPalette::derive(Rgba::rgb(20, 20, 30), true);
        assert_eq!(dark.on_accent, Rgba::WHITE);
    }

    // ---- P1-3 对比度兜底 ----

    #[test]
    fn contrast_fallback_is_a_noop_when_already_ok() {
        // 前景**不能是白色**：深色表面上兜底正是「往白混」，白前景混了也等于没混，
        // 于是「不达标也照样返回原值」这种坏实现它抓不到（证伪时抓到的假测试）。
        let fg = Rgba::rgb(0xCC, 0xCC, 0xCC);
        assert!(
            contrast_ratio(fg, SURFACE_DARK) >= MIN_SURFACE_CONTRAST,
            "前提：这条用例的输入本来就该达标"
        );
        let got = ensure_surface_contrast(fg, SURFACE_DARK, MIN_SURFACE_CONTRAST);
        assert_eq!(got, fg, "已达标时必须原样返回（尊重原色）");
    }

    #[test]
    fn contrast_fallback_moves_away_from_the_surface() {
        // 深色表面上给一个同样深的颜色 ⇒ 必须往白混到 ≥ 3.0
        let fg = Rgba::rgb(0x22, 0x22, 0x26);
        let got = ensure_surface_contrast(fg, SURFACE_DARK, MIN_SURFACE_CONTRAST);
        assert!(
            contrast_ratio(got, SURFACE_DARK) >= MIN_SURFACE_CONTRAST,
            "兜底后必须达标：实际 {}",
            contrast_ratio(got, SURFACE_DARK)
        );
        assert!(got.r > fg.r, "深色表面上必须往亮的方向混");
        // 浅色表面上同理往暗走
        let fg2 = Rgba::rgb(0xEE, 0xEE, 0xEE);
        let got2 = ensure_surface_contrast(fg2, SURFACE_LIGHT, MIN_SURFACE_CONTRAST);
        assert!(contrast_ratio(got2, SURFACE_LIGHT) >= MIN_SURFACE_CONTRAST);
        assert!(got2.r < fg2.r, "浅色表面上必须往暗的方向混");
    }

    #[test]
    fn contrast_fallback_never_exceeds_max_mix() {
        // 一个怎么混都到不了 3.0 的极端：要求 20.0
        let fg = Rgba::rgb(0x22, 0x22, 0x26);
        let got = ensure_surface_contrast(fg, SURFACE_DARK, 20.0);
        let mixed = fg.mix(Rgba::WHITE, MAX_CONTRAST_MIX);
        assert_eq!(got, mixed, "不达标时最多混到 MAX_CONTRAST_MIX，不许越界");
    }

    // ---- P1-4 / P1-5 动效 ----

    #[test]
    fn frame_table_matches_the_plan() {
        assert_eq!(motion_plan(Transition::TrackChange, MotionTier::Full).frames, 3);
        assert_eq!(motion_plan(Transition::PlayPause, MotionTier::Full).frames, 2);
        assert_eq!(motion_plan(Transition::ThemeSwitch, MotionTier::Full).frames, 4);
        assert_eq!(motion_plan(Transition::Hover, MotionTier::Full).frames, 1);
    }

    #[test]
    fn reduced_keeps_alpha_frames_but_drops_offset_and_growth() {
        let p = motion_plan(Transition::TrackChange, MotionTier::Reduced);
        assert_eq!(p.frames, 3, "Reduced 档保留 alpha 过渡的帧数");
        assert!(!p.allow_offset && !p.allow_growth, "位移与生长必须去掉");
    }

    #[test]
    fn instant_is_zero_frames() {
        let p = motion_plan(Transition::ThemeSwitch, MotionTier::Instant);
        assert_eq!(p.frames, 0, "Instant 档零时长（调用方仍要更新透明度）");
    }

    #[test]
    fn tier_degrades_without_gpu_or_with_reduced_motion() {
        assert_eq!(motion_tier_for(true, false, false, false), MotionTier::Full);
        assert_eq!(
            motion_tier_for(false, false, false, false),
            MotionTier::Instant,
            "GPU 不可用 ⇒ 零时长"
        );
        assert_eq!(
            motion_tier_for(true, true, false, false),
            MotionTier::Reduced,
            "GPU 丢过 ⇒ 降级"
        );
        assert_eq!(
            motion_tier_for(true, false, true, false),
            MotionTier::Reduced,
            "系统要求减少动效 ⇒ 降级"
        );
        assert_eq!(
            motion_tier_for(true, false, false, true),
            MotionTier::Reduced,
            "高对比度 ⇒ 至少降级到 Reduced（P1-10）"
        );
        // 高对比度但 GPU 已不可用：Instant 优先（更严格）。
        assert_eq!(
            motion_tier_for(false, false, false, true),
            MotionTier::Instant,
            "GPU 不可用时高对比度仍取最严格的 Instant"
        );
    }

    /// P1-10 接线：换曲封面淡入按档位收帧。
    ///
    /// 证伪：把 `cover_fade_frames_for` 的 `Reduced` 分支改成返回 `base`（不缩短）
    /// ⇒ `Reduced` 那条断言红（应为 1 实为 4）。
    /// 再把 `Instant` 分支改成返回 `base` ⇒ 零帧那条断言红。
    #[test]
    fn cover_fade_frames_shrink_with_tier() {
        assert_eq!(cover_fade_frames_for(MotionTier::Full, 4), 4, "Full 原样");
        assert_eq!(
            cover_fade_frames_for(MotionTier::Reduced, 4),
            1,
            "Reduced 压到 1 帧：保留「变了」这个信息，去掉过程"
        );
        assert_eq!(cover_fade_frames_for(MotionTier::Instant, 4), 0, "Instant 直接换图");
        // base 是 1 时 Reduced 不能再压成 0 —— 0 等价于「不做过渡」，语义越档。
        assert_eq!(cover_fade_frames_for(MotionTier::Reduced, 1), 1);
        assert_eq!(cover_fade_frames_for(MotionTier::Reduced, 0), 0);
    }

    /// P1-10 接线：暂停遮罩在任何档位下都必须能出现（帧数 ≥ 1）。
    ///
    /// 证伪：把 `Instant` 分支并入 `Full` 分支以外的 `0`（写 `MotionTier::Instant => 0`）
    /// ⇒ 最后那条「Instant 也必须 ≥1」断言红；遮罩状态机会永远停在 FadingIn。
    #[test]
    fn scrim_always_reaches_dimmed() {
        assert_eq!(scrim_fade_frames_for(MotionTier::Full, 2), 2, "Full 原样");
        assert_eq!(scrim_fade_frames_for(MotionTier::Reduced, 2), 1, "Reduced 一帧到位");
        assert_eq!(
            scrim_fade_frames_for(MotionTier::Instant, 2),
            1,
            "Instant 也必须 ≥1：遮罩是状态信息，不是装饰"
        );
        // 三档一律 ≥1，这是「遮罩永远能出现」的硬不变量。
        for tier in [MotionTier::Full, MotionTier::Reduced, MotionTier::Instant] {
            assert!(
                scrim_fade_frames_for(tier, 2) >= 1,
                "{tier:?} 档遮罩帧数必须 ≥1，否则永远画不出来"
            );
        }
    }

    /// P1-10 接线：降级档下柱体 alpha 不再随电平变化（消除闪烁）。
    ///
    /// 证伪：把 `bar_base_alpha_for` 的 `Reduced` 分支改回 `base`
    /// ⇒ 「Reduced 抬到满」那条断言红（应为 255 实为 140）。
    #[test]
    fn bar_base_alpha_lifts_when_degraded() {
        assert_eq!(
            bar_base_alpha_for(MotionTier::Full, BAR_BASE_ALPHA),
            BAR_BASE_ALPHA,
            "Full 保留随电平的透明度层次"
        );
        assert_eq!(
            bar_base_alpha_for(MotionTier::Reduced, BAR_BASE_ALPHA),
            BAR_FULL_ALPHA,
            "Reduced：柱体不随电平闪，直接实心"
        );
        assert_eq!(
            bar_base_alpha_for(MotionTier::Instant, BAR_BASE_ALPHA),
            BAR_FULL_ALPHA,
            "Instant 同 Reduced"
        );
    }

    /// P1-10 接线：峰值帽只在 Full 档画。
    ///
    /// 证伪：把 `peak_cap_enabled_for` 改成恒 `true`
    /// ⇒ 两条「不画」断言全红（应为 false 实为 true）。
    #[test]
    fn peak_cap_only_in_full_tier() {
        assert!(peak_cap_enabled_for(MotionTier::Full), "Full 画峰值帽");
        assert!(
            !peak_cap_enabled_for(MotionTier::Reduced),
            "Reduced 不画：峰值帽是柱落下时的持续相对运动"
        );
        assert!(!peak_cap_enabled_for(MotionTier::Instant), "Instant 不画");
    }

    // ---- 强调色与歌词三档墨色 ----

    /// 合成后的**平均灰度**（与真机取证脚本 `remeasure.py` 取笔画核心 p99 对齐，
    /// 实测两者吻合到 ±1，所以可用名义合成做回归）。
    fn gray(c: Rgba) -> f32 {
        (c.r as f32 + c.g as f32 + c.b as f32) / 3.0
    }

    /// **强调色在半透明任务栏上必须达标,且判据表面必须是实测值**。
    ///
    /// # 这条挡的是「用错表面常量」的静默失效
    ///
    /// 任务栏半透明,实测合成后表面 ≈105 灰度;而 [`SURFACE_DARK`] 是 `0x1A1A1E`(26),
    /// 那是不透明面板的底色。拿 26 去判,`#E9B7C4` 会得出 9.9:1、被
    /// [`ensure_surface_contrast`] 判为达标原样返回,真实屏上却只有 3.15:1。
    ///
    /// # 为什么断言是「夹在 3.0..6.0」而不是「≥3.0」
    ///
    /// 第一版只写 `>= 3.0`,证伪时把 `TASKBAR_TRANSLUCENT_DARK` 改成 26 —— **测试不红**。
    /// 因为表面越暗、对比度越高,单向门槛根本挡不住「表面填错成纯底」。
    /// 所以必须同时钉住上界:对比度高到不像话,说明用的表面不对。
    ///
    /// 证伪:把 `TASKBAR_TRANSLUCENT_DARK` 改成 `SURFACE_DARK` ⇒ 红(9.9 超上界);
    /// 把 `ACCENT_DARK` 推得很暗 ⇒ 红(低于 3.0)。
    #[test]
    fn accent_meets_graphic_contrast_on_real_taskbar() {
        // 实测任务栏表面本身要钉住(它是取证数据,不该悄悄漂移)
        let g =
            (TASKBAR_TRANSLUCENT_DARK.r as u16 + TASKBAR_TRANSLUCENT_DARK.g as u16 + TASKBAR_TRANSLUCENT_DARK.b as u16)
                / 3;
        assert!(
            (95..=115).contains(&g),
            "TASKBAR_TRANSLUCENT_DARK 灰度 {g} 不在实测区间 95..=115 —— 这不是半透明任务栏"
        );

        let c = contrast_ratio(ACCENT_DARK, TASKBAR_TRANSLUCENT_DARK);
        assert!(c >= 3.0, "深色强调色 vs 半透明任务栏只有 {c:.2}:1(门槛 3.0)");
        assert!(
            c <= 6.0,
            "对比度 {c:.2}:1 高得可疑 —— 判据表面多半被填成了不透明纯底([`SURFACE_DARK`]),\
             那会掩盖真实屏幕上的低对比"
        );

        let c = contrast_ratio(ACCENT_LIGHT, SURFACE_LIGHT);
        assert!(c >= 3.0, "浅色强调色 vs 浅任务栏只有 {c:.2}:1");
    }

    /// **已唱档必须比未唱档亮**，否则层级倒挂。
    ///
    /// # 这条挡的是「已唱档比未唱档还暗」的配色（层级倒挂）
    ///
    /// 候选 `#E9B7C4` 合成后只有灰度 204，比 rest（211）**还暗** ——
    /// 已唱的字会比没唱的更沉，完全反向。本测试就是当时把 ACCENT_DARK
    /// 从 `#E9B7C4` 换成 `#F5D5DE` 的依据。
    ///
    /// 证伪：把 `ACCENT_DARK` 改回 `rgb(0xE9, 0xB7, 0xC4)` ⇒ 红（差值变负）。
    #[test]
    fn lit_is_brighter_than_rest() {
        let ink = lyric_ink(true);
        let bg = TASKBAR_TRANSLUCENT_DARK;
        let gap = gray(composite_over(ink.lit, bg)) - gray(composite_over(ink.rest, bg));
        assert!(
            gap >= 10.0,
            "深色主题已唱档只比未唱亮 {gap:.1} 级（要求 ≥10）—— 层级立不起来"
        );
    }

    /// **三档必须有可分辨的亮度阶梯**，且 rest 与 next 必须是两个不同值。
    ///
    /// # 色相维度已按用户裁决撤掉（2026-12-12 回退白色）
    ///
    /// 曾一度用「已唱=强调色（色相）+ 未唱/下一行=中性色（alpha）」双维度分层级，
    /// 因为旧实现「有逐字时的未唱当前行」与「下一行」**用同一个常量**
    /// （旧 `session.rs:3342` 的 `theme.text_secondary`）⇒ 两档在屏幕上压根同值。
    /// 那个 bug 的修复方式是**让两档取不同 alpha**（180 / 150），不是色相。
    /// 所以回退白色后层级依然成立，本测试钉的就是这条：
    /// 一旦有人把 rest/next 又写成同一个常量，立刻红。
    ///
    /// 证伪：把 `lit` 改成 `neutral.with_alpha(255)`（纯白，无色相）⇒ 第二条断言红。
    #[test]
    fn ink_has_luminance_ladder_and_is_neutral() {
        let ink = lyric_ink(true);
        let bg = TASKBAR_TRANSLUCENT_DARK;
        let (l, r, n) = (
            gray(composite_over(ink.lit, bg)),
            gray(composite_over(ink.rest, bg)),
            gray(composite_over(ink.next, bg)),
        );
        assert!(l > r && r > n, "亮度必须严格递减：lit {l:.0} rest {r:.0} next {n:.0}");
        assert!(r - n >= 12.0, "rest 与 next 只差 {:.0} 级，下一行分不出来", r - n);

        // 三档必须都是中性色（白色系回退后不再有粉相）
        for (name, c) in [("lit", ink.lit), ("rest", ink.rest), ("next", ink.next)] {
            let d = c.r.max(c.g).max(c.b).saturating_sub(c.r.min(c.g).min(c.b));
            assert!(d <= 2, "{name} 档出现色相（通道差 {d}）—— 已裁决回退白色系");
        }
        // 核心钉子：rest 与 next 必须是**两个不同的 alpha**。
        // 旧缺陷就是两者同值（同一个 text_secondary），屏幕上分不出主次。
        assert!(
            ink.rest.a > ink.next.a,
            "rest(a{}) 与 next(a{}) 必须分档，否则层级倒挂复发",
            ink.rest.a,
            ink.next.a
        );
    }

    /// **深浅两套主题的极性必须相反**，且合成后都过对比度门槛、已唱档都最突出。
    ///
    /// # 这条为什么必须用 `contrast_on` 而不是 `contrast_ratio`
    ///
    /// `contrast_ratio` 只认 RGB、忽略 alpha。浅底上 `rgba(0,0,0,150)` 按纯色判是
    /// 18.9:1，但合成后只有灰度 100、对比 5.33:1 —— 用它判会得出「rest 比 lit 突出得多」
    /// 的假结论（本测试第一版就是这么红的）。**判半透明色必须先合成。**
    ///
    /// 证伪：把浅色的 `LYRIC_REST_ALPHA_LIGHT` 从 150 提到 200 ⇒ rest 反超 lit ⇒ 红。
    #[test]
    fn ink_polarity_mirrors_between_themes() {
        let dark = lyric_ink(true);
        let light = lyric_ink(false);
        let bgd = TASKBAR_TRANSLUCENT_DARK;
        let bgl = SURFACE_LIGHT;

        // 极性相反：深底文字比背景亮、浅底文字比背景暗
        assert!(gray(composite_over(dark.next, bgd)) > gray(bgd));
        assert!(gray(composite_over(light.next, bgl)) < gray(bgl));

        // 三档合成后都过 3.0（小字在任务栏上按 3.0 兜，理想 4.5）
        for (name, ink, bg) in [("深色", dark, bgd), ("浅色", light, bgl)] {
            for (档, c) in [("lit", ink.lit), ("rest", ink.rest), ("next", ink.next)] {
                let ct = contrast_on(c, bg);
                assert!(ct >= 3.0, "{name} {档} 合成后对比度只有 {ct:.2}:1");
            }
            // 已唱档必须是最突出的（对比度不低于 rest）
            let cl = contrast_on(ink.lit, bg);
            let cr = contrast_on(ink.rest, bg);
            assert!(
                cl >= cr * 0.95,
                "{name} 已唱档({cl:.2}) 弱于未唱档({cr:.2})，层级会倒挂"
            );
        }
    }

    /// 三档的 alpha 语义：已唱满 alpha，其余两档走各自主题的常量表。
    ///
    /// 证伪：把 `lit: accent_for(dark)` 改成 `accent_for(dark).with_alpha(180)` ⇒ 红。
    #[test]
    fn lit_uses_full_alpha() {
        let ink = lyric_ink(true);
        assert_eq!(ink.lit.a, 255, "已唱档必须满 alpha（突出靠色相，再叠 alpha 只会削弱）");
        assert_eq!(ink.rest.a, LYRIC_REST_ALPHA_DARK);
        assert_eq!(ink.next.a, LYRIC_NEXT_ALPHA_DARK);
        let light = lyric_ink(false);
        assert_eq!(light.lit.a, 255);
        assert_eq!(light.rest.a, LYRIC_REST_ALPHA_LIGHT);
        assert_eq!(light.next.a, LYRIC_NEXT_ALPHA_LIGHT);
    }

    /// **无逐字时当前行用 `plain`，且它必须比 rest 亮**。
    ///
    /// # 这条挡的是什么
    ///
    /// 没有 YRC 就没有已唱/未唱之分。若此时仍拿 rest（a180）画当前行，
    /// 当前行与下一行的亮度差只剩 18 级 —— 「正在唱的这行」不够突出，
    /// 观感退化成「两行一样重」。
    ///
    /// 取 230 与旧 `Theme::DARK.text_primary` 同值，保证无逐字时**不劣化** v0.3 观感。
    ///
    /// 证伪：把 `plain` 写成 `neutral.with_alpha(rest_a)` ⇒ 红。
    #[test]
    fn plain_is_brighter_than_rest_for_non_karaoke_lines() {
        let ink = lyric_ink(true);
        let bg = TASKBAR_TRANSLUCENT_DARK;
        let gp = gray(composite_over(ink.plain, bg));
        let gr = gray(composite_over(ink.rest, bg));
        assert!(
            gp - gr >= 15.0,
            "plain({gp:.0}) 没比 rest({gr:.0}) 亮够，无逐字时当前行不突出"
        );
        assert_eq!(ink.plain.a, LYRIC_PLAIN_ALPHA);
        // 无逐字时不该有强调色（没有「唱到哪」可表达，染色只会误导）
        let spread = ink
            .plain
            .r
            .max(ink.plain.b)
            .saturating_sub(ink.plain.r.min(ink.plain.b));
        assert!(spread <= 2, "plain 必须是中性色（通道差 {spread}）");
    }

    /// **柱体 alpha 必须随电平单调上升，且两端取值正确。**
    ///
    /// 这是频谱「呼吸感」的唯一来源 —— 圆角只解决形状廉价感，
    /// 静止半透明、响起来实心才让它跟着音乐动。
    ///
    /// 证伪：把 `bar_alpha` 写成恒 `BAR_FULL_ALPHA` ⇒ 红（静止时也该是基线）。
    #[test]
    fn bar_alpha_rises_with_level() {
        assert_eq!(bar_alpha(0.0), BAR_BASE_ALPHA, "静止应是基线 alpha");
        assert_eq!(bar_alpha(1.0), BAR_FULL_ALPHA, "满幅应不透明");
        assert!(bar_alpha(0.25) < bar_alpha(0.5), "低电平应更透明");
        assert!(bar_alpha(0.5) < bar_alpha(0.75), "高电平应更实");
        // 越界与非有限值必须夹住，不能溢出成 0 或 panic
        assert_eq!(bar_alpha(-1.0), BAR_BASE_ALPHA);
        assert_eq!(bar_alpha(2.0), BAR_FULL_ALPHA);
        assert_eq!(bar_alpha(f32::NAN), BAR_BASE_ALPHA, "NaN（无数据）应按静止处理");
        // +INF 是「电平爆表」不是「没数据」，必须饱和到满幅而非归零。
        assert_eq!(bar_alpha(f32::INFINITY), BAR_FULL_ALPHA);
        assert_eq!(bar_alpha(f32::NEG_INFINITY), BAR_BASE_ALPHA);
        // 基线必须真的「半透明」，否则动态范围没意义。
        // 常量断言写进 `const {}` 块，否则 clippy 报 assertions_on_constants。
        const {
            assert!(BAR_BASE_ALPHA < 200, "基线 alpha 太高，静止时看不出层次");
            assert!(BAR_FULL_ALPHA - BAR_BASE_ALPHA > 60, "动态范围太小，频谱看着是死的");
        }
    }

    /// [`accent_for`] 与 [`lyric_ink`] 的强调色必须同源（防止两处各写一份漂移）。
    #[test]
    fn accent_and_ink_share_one_source() {
        assert_eq!(accent_for(true), ACCENT_DARK);
        assert_eq!(accent_for(false), ACCENT_LIGHT);
        assert_eq!(lyric_ink(true).lit, accent_for(true), "已唱档就是图形强调色，不许另配");
        assert_eq!(lyric_ink(false).lit, accent_for(false));
    }

    /// `composite_over` 的边界：a=255 得原色、a=0 得背景色。
    ///
    /// 证伪：把 `f` 写成 `fg.a as f32`（漏除 255）⇒ 红。
    #[test]
    fn composite_over_endpoints() {
        let bg = Rgba::rgb(10, 20, 30);
        assert_eq!(
            composite_over(Rgba::rgb(200, 100, 50).with_alpha(255), bg),
            Rgba::rgb(200, 100, 50)
        );
        assert_eq!(composite_over(Rgba::rgb(200, 100, 50).with_alpha(0), bg), bg);
        let half = composite_over(Rgba::WHITE.with_alpha(128), bg);
        assert!((half.r as i32 - 132).abs() <= 1, "a128 混白应≈132，实际 {}", half.r);
    }

    /// `HoverPalette::from_accent`：RGB 取强调色、alpha 仍用悬停三档固定值；
    /// `from_foreground` 是它的特例（默认关时逐字节不变）。
    #[test]
    fn hover_palette_from_accent_keeps_alpha_ladder() {
        let accent = Rgba::rgb(0x7D, 0xC9, 0xF8);
        let p = HoverPalette::from_accent(accent);
        for (name, c, a) in [
            ("plate", p.plate, HOVER_PLATE_ALPHA),
            ("border", p.border, HOVER_BORDER_ALPHA),
            ("icon_hover", p.icon_hover, 255),
            ("plate_pressed", p.plate_pressed, HOVER_PRESSED_ALPHA),
        ] {
            assert_eq!(c.a, a, "{name} 的 alpha 必须沿用悬停档位");
            assert_eq!((c.r, c.g, c.b), (0x7D, 0xC9, 0xF8), "{name} 的 RGB 必须是传入的强调色");
        }
        let fg = Rgba::rgb(0xF0, 0xF0, 0xF0);
        assert_eq!(HoverPalette::from_foreground(fg), HoverPalette::from_accent(fg));
    }

    #[test]
    fn v21_rgba_mix_non_finite_returns_self_like_render_layer() {
        let a = Rgba::new(10, 20, 30, 40);
        let b = Rgba::new(200, 210, 220, 230);
        for t in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(a.mix(b, t), a, "非有限 t={t} 必须退化为 self");
        }
        assert_eq!(a.mix(b, 0.0), a);
        assert_eq!(a.mix(b, 1.0), b);
        let mid = a.mix(b, 0.5);
        assert_eq!(mid, Rgba::new(105, 115, 125, 135));
    }

    #[test]
    fn v21_color_transition_ms_matches_two_axis_matrix() {
        assert_eq!(color_transition_ms(MotionTier::Full), 200);
        assert_eq!(color_transition_ms(MotionTier::Reduced), 100);
        assert_eq!(color_transition_ms(MotionTier::Instant), 0);
    }
}
