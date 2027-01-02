// SPDX-License-Identifier: GPL-3.0-only
//! 配置结构（§8.7 / AC-4.7 / AC-6.5 / AC-NF1.6 / AC-NF7.4 / AC-MD2.4）。
//!
//! # 为什么结构在 `core`
//!
//! §8.1 把「配置结构」划给了纯函数层。这里**只有数据与约束**：
//! 默认值、取值范围、字符串 ↔ 枚举的映射、迁移与校验。
//! 真正的读盘/写盘（`directories` 解析路径、原子替换、IO 错误）在
//! `meowody-app::config` 里，因为 `core` 不允许有 IO 依赖。
//!
//! 这样拆的好处：所有「配置读错了会怎样」的分支都能在 `core` 里穷举单测，
//! 不需要碰文件系统（AC-NF6.1）。
//!
//! # 兼容策略
//!
//! 需求 §8.7 明确「必含字段之外**不做兼容层**」，但要求「字段变更要写迁移函数并记日志」。
//! 因此每个字段都有 `#[serde(default)]`，缺失按默认值补齐；
//! [`Config::migrate`] 负责把旧版本升到当前版本，并把每一步变化写进返回值，
//! 由上层记日志。

use serde::{Deserialize, Serialize};

/// 当前配置版本。改字段语义时 +1，并在 [`Config::migrate`] 里补一步。
///
/// v2：删除 `orientation` 字段（用户裁决「方向自动识别，不要让人瞎整」）。
/// v3：新增外观可调项（A-6 用户裁决：歌词字号 / 图标避让开关；当时的 seek 精度项后已移除）。
/// v4：批次 1 文本处理：新增署名/占位过滤与假名/括号隐藏开关。
/// v5：批次 2 频谱样式与采样（六种样式、高度、灵敏度、采样率、相对增益、取色、采集源）。
/// v6：批次 3 歌词文字层（逐字擦亮/柔和过渡/配色，居中与对齐）。
/// v7：批次 4 间距、整列滚动与流畅度（间距档位与微调、整列过渡、时长）。
/// v8：批次 5 任务栏磨砂背景（材质、空闲保持、底色层、封面模糊纹理层、纹理透明度、浓度、风格、共存提示）。
/// v9：批次 6 附加项（全局快捷键开关、无歌词结果缓存开关）。
/// v10：媒体条美化（媒体条场景、封面柔光、悬停显示时间；频谱第 7 样式 `bottom_wave`）。
/// v11：旧 `spectrum.style = "bottom_wave"` 读取时归并为默认的面积样式（`spectrum.enabled` 原值保留）。
/// v12：批次 8 媒体条颜色与应用主题彻底解耦（旧「跟随主题」颜色归并为白色，两层不透明度改为绝对百分比）。
/// v13：设置窗口背景三档（玻璃 / 磨砂 / 不透明，默认磨砂；实时底图 Phase A）。
/// v14：SMTC 通用多会话目录的「播放来源」选择策略与白名单（默认自动、不过滤；v2.7.0 · S6）。
/// v15：歌词子系统升级（歌词升级 L6）：在线源启用集/优先级/逐字优先/在线规则、本地歌词目录与模式、
/// 译文+音译并存、失败重试预算、歌词 v2 管线本地灰度开关。旧文件缺字段时由 serde 补齐默认值
/// （网易云+QQ 默认开、酷狗/汽水默认关、无本地目录、重试预算 0=默认、v2 管线开）。
pub const CONFIG_VERSION: u32 = 15;

/// 歌词当前行字号的取值区间（Epx，按 96dpi 基准）。
///
/// 上限 23 是「槽宽 48 Epx 下仍能排下 2 列」的实测上限；下限 15 是「小到仍然可读」的下限。
/// 下一行字号恒为 `当前行 − [`LYRIC_NEXT_DELTA_EPX`]`，不单独给设置项（用户裁决只调一个）。
pub const LYRIC_CUR_EPX_MIN: u8 = 15;
/// 见 [`LYRIC_CUR_EPX_MIN`]。
pub const LYRIC_CUR_EPX_MAX: u8 = 23;
/// 默认当前行字号（Epx）。P1-3 真机定稿值。
pub const LYRIC_CUR_EPX_DEFAULT: u8 = 19;
/// 下一行比当前行小多少 Epx（固定值；v1.11.1 用户反馈「小字再小一个字号」：2 → 3）。
///
/// 当前行不受影响；小字在交叉轴上仍向当前行方向上提 1 Epx（见
/// `meowody_core::layout::LYRIC_ROW_NEXT_LIFT_EPX`），与更小一号共同形成两行的字号层级。
pub const LYRIC_NEXT_DELTA_EPX: u8 = 3;

// ---- 批次 4：间距 / 整列动画（4a / 4b）----

/// 组件间距档位（4a）。档位只调「间距」本身，不动字号、字号差与对齐方式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LyricSpacingPreset {
    /// 紧凑：更小的组件间隙与歌词内部间距。
    Compact,
    /// 均衡（默认）：与批次 3 的既有几何完全一致。
    #[default]
    Balanced,
    /// 信息丰富：更舒展的间隙与歌词内部间距。
    Rich,
}

impl LyricSpacingPreset {
    /// 设置窗口顺序。
    pub const ALL: [Self; 3] = [Self::Compact, Self::Balanced, Self::Rich];

    /// 配置文件里的字符串。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Balanced => "balanced",
            Self::Rich => "rich",
        }
    }

    /// 中文标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Compact => "紧凑",
            Self::Balanced => "均衡",
            Self::Rich => "信息丰富",
        }
    }

    /// 解析字符串。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "compact" => Some(Self::Compact),
            "balanced" => Some(Self::Balanced),
            "rich" => Some(Self::Rich),
            _ => None,
        }
    }

    /// 在微调值之上叠加的组件间隙偏移（Epx）。均衡档为 0 ⇒ 旧几何不变。
    pub const fn gap_delta_epx(self) -> i16 {
        match self {
            Self::Compact => -1,
            Self::Balanced => 0,
            Self::Rich => 2,
        }
    }

    /// 歌词内部间距（主字距 / 列间距）相对基准的百分比。
    pub const fn internal_scale_percent(self) -> u16 {
        match self {
            Self::Compact => 75,
            Self::Balanced => 100,
            Self::Rich => 150,
        }
    }
}

/// 歌词换句 / 切歌弹簧过渡的感知时长档位（4b；v2.6.0 起接入弹簧模型）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LyricMotionDuration {
    /// 短。
    Short,
    /// 标准（默认）。
    #[default]
    Normal,
    /// 长。
    Long,
}

impl LyricMotionDuration {
    /// 设置窗口顺序。
    pub const ALL: [Self; 3] = [Self::Short, Self::Normal, Self::Long];

    /// 配置文件里的字符串。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Short => "short",
            Self::Normal => "normal",
            Self::Long => "long",
        }
    }

    /// 中文标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Short => "短",
            Self::Normal => "标准",
            Self::Long => "长",
        }
    }

    /// 解析字符串。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "short" => Some(Self::Short),
            "normal" => Some(Self::Normal),
            "long" => Some(Self::Long),
            _ => None,
        }
    }

    /// 弹簧过渡的感知时长（毫秒）。
    ///
    /// v2.4.6 起单行与成对两行共用同一时长（`paired` 参数仅为兼容旧调用保留）：
    /// 短 180 / 标准 300 / 长 480ms。v2.6.0 起该值作为弹簧过渡的感知时长 D，
    /// 弹簧响应 0.72D、临界阻尼 1.0（无过冲/不回弹）、L2 错峰 0.12D、入场延迟 0.34D
    /// （详见 `TransitionTiming`）。
    pub const fn duration_ms(self, _paired: bool) -> u64 {
        match self {
            Self::Short => 180,
            Self::Normal => 300,
            Self::Long => 480,
        }
    }
}

/// 组件间距与微调（批次 4a）。所有数值最终都会夹到 `*_MIN..=*_MAX`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LyricsSpacingConfig {
    /// 间距档位：紧凑 / 均衡 / 信息丰富。
    pub preset: LyricSpacingPreset,
    /// 封面与频谱之间的间隙微调（Epx，叠加档位偏移）。
    pub cover_spectrum_gap_epx: u8,
    /// 频谱与歌词之间的间隙微调（Epx，叠加档位偏移）。
    pub spectrum_lyrics_gap_epx: u8,
    /// 固定歌词框宽度（Epx）；`0` = 自动（沿用可用槽宽）。
    pub lyric_box_width_epx: u16,
    /// 下一行相对当前行的错开量（Epx）。
    pub next_line_offset_epx: u8,
    /// 封面四周留白（Epx，画面内缩，不改变布局占位）。
    pub cover_margin_epx: u8,
    /// 歌词槽末端渐隐带长度（Epx）。
    pub lyric_edge_fade_epx: u8,
}

impl Default for LyricsSpacingConfig {
    fn default() -> Self {
        Self {
            preset: LyricSpacingPreset::Balanced,
            cover_spectrum_gap_epx: 2,
            spectrum_lyrics_gap_epx: 0,
            lyric_box_width_epx: LYRIC_BOX_WIDTH_AUTO_EPX,
            next_line_offset_epx: 2,
            cover_margin_epx: 2,
            lyric_edge_fade_epx: 24,
        }
    }
}

/// 整列位移动画设置（批次 4b）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LyricsMotionConfig {
    /// 整列滚动 / 推进 / 淡入淡出总开关。
    pub transition_enabled: bool,
    /// 动画时长档位：短 / 标准 / 长。
    pub duration: LyricMotionDuration,
}

impl Default for LyricsMotionConfig {
    fn default() -> Self {
        Self {
            transition_enabled: true,
            duration: LyricMotionDuration::Normal,
        }
    }
}

/// 封面与频谱间隙最小值（Epx，微调值）。
pub const COVER_SPECTRUM_GAP_MIN_EPX: u8 = 0;
/// 封面与频谱间隙最大值（Epx，微调值）。
pub const COVER_SPECTRUM_GAP_MAX_EPX: u8 = 12;
/// 频谱与歌词间隙最小值（Epx，微调值）。
pub const SPECTRUM_LYRICS_GAP_MIN_EPX: u8 = 0;
/// 频谱与歌词间隙最大值（Epx，微调值）。
pub const SPECTRUM_LYRICS_GAP_MAX_EPX: u8 = 12;
/// 固定歌词框宽度：0 表示自动。
pub const LYRIC_BOX_WIDTH_AUTO_EPX: u16 = 0;
/// 固定歌词框宽度下限（Epx，非自动时）。
pub const LYRIC_BOX_WIDTH_MIN_EPX: u16 = 96;
/// 固定歌词框宽度上限（Epx）。
pub const LYRIC_BOX_WIDTH_MAX_EPX: u16 = 320;
/// 下一行错开量最小值（Epx）。
pub const NEXT_LINE_OFFSET_MIN_EPX: u8 = 0;
/// 下一行错开量最大值（Epx）。
pub const NEXT_LINE_OFFSET_MAX_EPX: u8 = 8;
/// 封面留白最小值（Epx）。
pub const COVER_MARGIN_MIN_EPX: u8 = 0;
/// 封面留白最大值（Epx）。
pub const COVER_MARGIN_MAX_EPX: u8 = 6;
/// 歌词槽末端渐隐带长度最小值（Epx）。
pub const LYRIC_EDGE_FADE_MIN_EPX: u8 = 0;
/// 歌词槽末端渐隐带长度最大值（Epx）。
pub const LYRIC_EDGE_FADE_MAX_EPX: u8 = 64;

impl LyricsSpacingConfig {
    /// 封面与频谱的实际间隙（Epx，已叠加档位偏移并夹到安全范围）。
    pub fn effective_cover_spectrum_gap_epx(&self) -> u8 {
        (i16::from(self.cover_spectrum_gap_epx) + self.preset.gap_delta_epx()).clamp(0, 24) as u8
    }

    /// 频谱与歌词的实际间隙（Epx，已叠加档位偏移并夹到安全范围）。
    pub fn effective_spectrum_lyrics_gap_epx(&self) -> u8 {
        (i16::from(self.spectrum_lyrics_gap_epx) + self.preset.gap_delta_epx()).clamp(0, 24) as u8
    }

    /// 当前档位下歌词内部间距的缩放百分比。
    pub const fn internal_scale_percent(&self) -> u16 {
        self.preset.internal_scale_percent()
    }

    /// 主字距（物理像素）：随字号线性缩放并取整，最低 1 px。
    ///
    /// 基准 `2 / 19` 来自批次 3 的 `LYRIC_MAIN_GAP_EPX / LYRIC_CUR_EPX_DEFAULT`：
    /// 在默认 19 Epx 字号下四舍五入恰为 2 px，因此「均衡」档与旧观感逐像素一致。
    pub fn main_gap_px(&self, font_px: f32) -> i32 {
        let base = if font_px.is_finite() && font_px > 0.0 {
            font_px * (2.0 / f32::from(LYRIC_CUR_EPX_DEFAULT))
        } else {
            0.0
        };
        ((base * f32::from(self.internal_scale_percent()) / 100.0).round() as i32).max(1)
    }

    /// 竖排列间距（物理像素）：沿用旧 `4 Epx` 基准，再按档位缩放并四舍五入。
    pub fn column_gap_px(&self, dpi: u32) -> i32 {
        let base = crate::px_from_epx(4, dpi) as f32;
        ((base * f32::from(self.internal_scale_percent()) / 100.0).round() as i32).max(1)
    }

    /// 下一行相对当前行的错开量（物理像素）。
    pub fn next_line_offset_px(&self, dpi: u32) -> i32 {
        crate::px_from_epx(i32::from(self.next_line_offset_epx), dpi)
    }

    /// 歌词槽末端渐隐带长度（物理像素）。
    pub fn edge_fade_px(&self, dpi: u32) -> i32 {
        crate::px_from_epx(i32::from(self.lyric_edge_fade_epx), dpi)
    }

    /// 封面四周留白（物理像素）。
    pub fn cover_margin_px(&self, dpi: u32) -> i32 {
        crate::px_from_epx(i32::from(self.cover_margin_epx), dpi)
    }

    /// 把越界值夹回安全范围，返回是否发生了夹取。
    pub fn clamp(&mut self) -> bool {
        let before = *self;
        self.cover_spectrum_gap_epx = self
            .cover_spectrum_gap_epx
            .clamp(COVER_SPECTRUM_GAP_MIN_EPX, COVER_SPECTRUM_GAP_MAX_EPX);
        self.spectrum_lyrics_gap_epx = self
            .spectrum_lyrics_gap_epx
            .clamp(SPECTRUM_LYRICS_GAP_MIN_EPX, SPECTRUM_LYRICS_GAP_MAX_EPX);
        if self.lyric_box_width_epx != LYRIC_BOX_WIDTH_AUTO_EPX {
            self.lyric_box_width_epx = self
                .lyric_box_width_epx
                .clamp(LYRIC_BOX_WIDTH_MIN_EPX, LYRIC_BOX_WIDTH_MAX_EPX);
        }
        self.next_line_offset_epx = self
            .next_line_offset_epx
            .clamp(NEXT_LINE_OFFSET_MIN_EPX, NEXT_LINE_OFFSET_MAX_EPX);
        self.cover_margin_epx = self.cover_margin_epx.clamp(COVER_MARGIN_MIN_EPX, COVER_MARGIN_MAX_EPX);
        self.lyric_edge_fade_epx = self
            .lyric_edge_fade_epx
            .clamp(LYRIC_EDGE_FADE_MIN_EPX, LYRIC_EDGE_FADE_MAX_EPX);
        before != *self
    }
}

/// 主题档位。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeMode {
    /// 跟随系统（默认）。
    #[default]
    Auto,
    /// 强制深色。
    Dark,
    /// 强制浅色。
    Light,
}

impl ThemeMode {
    /// 配置文件里的字符串。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    /// 全部取值。
    pub const ALL: [Self; 3] = [Self::Auto, Self::Dark, Self::Light];

    /// 中文标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "跟随系统",
            Self::Dark => "深色",
            Self::Light => "浅色",
        }
    }

    /// 解析字符串。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            _ => None,
        }
    }
}

// ---- 批次 5：任务栏磨砂背景 ----

/// 任务栏背景材质（批次 5）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackgroundMaterial {
    /// 透明：不绘制背景（默认，保持既有观感）。
    #[default]
    Transparent,
    /// 磨砂：在任务栏区域绘制半透明底色层与 / 或封面模糊纹理层。
    Frosted,
}

impl BackgroundMaterial {
    /// 全部取值（设置窗口顺序）。
    pub const ALL: [Self; 2] = [Self::Transparent, Self::Frosted];

    /// 配置文件里的字符串。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Transparent => "transparent",
            Self::Frosted => "frosted",
        }
    }

    /// 中文标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Transparent => "透明",
            Self::Frosted => "磨砂",
        }
    }

    /// 解析字符串（忽略首尾空白与大小写）。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "transparent" => Some(Self::Transparent),
            "frosted" => Some(Self::Frosted),
            _ => None,
        }
    }
}

/// 设置窗口背景档位（v13）。
///
/// 任务栏材质 [`BackgroundMaterial`] 只控制任务栏媒体条；本档位只控制**设置窗口**：
/// - `Glass` 玻璃（轻模糊）：实时底图 + 更薄遮罩；
/// - `Frosted` 磨砂（强模糊，默认）：实时底图 + 现有遮罩；
/// - `Opaque` 不透明（实色）：不采集底图，页面用实色 `#F7F7F9` / `#1C1C20`。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SettingsBackdrop {
    /// 玻璃：轻模糊（实时底图 + 薄遮罩）。
    Glass,
    /// 磨砂：强模糊（默认）。
    #[default]
    Frosted,
    /// 不透明：实色，不抓屏。
    Opaque,
}

impl SettingsBackdrop {
    /// 全部取值（设置窗口顺序）。
    pub const ALL: [Self; 3] = [Self::Glass, Self::Frosted, Self::Opaque];

    /// 配置文件 / 设置页 JSON 里的字符串。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Glass => "glass",
            Self::Frosted => "frosted",
            Self::Opaque => "opaque",
        }
    }

    /// 中文标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Glass => "玻璃",
            Self::Frosted => "磨砂",
            Self::Opaque => "不透明",
        }
    }

    /// 解析字符串（忽略首尾空白与大小写）。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "glass" => Some(Self::Glass),
            "frosted" => Some(Self::Frosted),
            "opaque" => Some(Self::Opaque),
            _ => None,
        }
    }
}

/// 任务栏背景风格（批次 5）。
///
/// 与其它枚举不同，[`BackgroundStyle::Invalid`] 是给手改配置准备的**回落档**：
/// 反序列化遇到任何不认识的字符串都落到 `Invalid` 而不是让整份配置读失败；
/// [`Config::validate`] 再把它夹回 [`BackgroundStyle::Neutral`] 并记一条修正。
/// `Serialize` 仍写出 `"invalid"`（与 [`Self::as_str`] 对称）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BackgroundStyle {
    /// 中性（默认）。
    #[default]
    Neutral,
    /// 冷色。
    Cool,
    /// 暖色。
    Warm,
    /// 封面色：从当前封面主色派生。
    Cover,
    /// 未知 / 非法值（只可能来自手改配置，校验后回落中性）。
    Invalid,
}

impl BackgroundStyle {
    /// 四个合法取值（设置窗口顺序；不含 [`BackgroundStyle::Invalid`]）。
    pub const ALL: [Self; 4] = [Self::Neutral, Self::Cool, Self::Warm, Self::Cover];

    /// 配置文件里的字符串。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Neutral => "neutral",
            Self::Cool => "cool",
            Self::Warm => "warm",
            Self::Cover => "cover",
            Self::Invalid => "invalid",
        }
    }

    /// 中文标签；`Invalid` 与中性同标签（它最终会回落到中性）。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Neutral | Self::Invalid => "中性",
            Self::Cool => "冷色",
            Self::Warm => "暖色",
            Self::Cover => "封面色",
        }
    }

    /// 解析字符串（忽略首尾空白与大小写）；未知字符串返回 `None`。
    ///
    /// `"invalid"` 也会被认成 [`BackgroundStyle::Invalid`]，与 [`Self::as_str`] 对称；
    /// 但反序列化不依赖 `parse` 的 `Option`：任何未知字符串都直接落到 `Invalid`。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "neutral" => Some(Self::Neutral),
            "cool" => Some(Self::Cool),
            "warm" => Some(Self::Warm),
            "cover" => Some(Self::Cover),
            "invalid" => Some(Self::Invalid),
            _ => None,
        }
    }

    /// 是否是四个合法档位之一。
    pub const fn is_valid(self) -> bool {
        !matches!(self, Self::Invalid)
    }

    /// 实际生效的风格：`Invalid` 回落到中性。
    pub const fn effective(self) -> Self {
        match self {
            Self::Invalid => Self::Neutral,
            other => other,
        }
    }
}

impl Serialize for BackgroundStyle {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

/// [`BackgroundStyle`] 的 serde 访问器：任何字符串都接受，未知值落到 [`BackgroundStyle::Invalid`]。
struct BackgroundStyleVisitor;

impl<'de> serde::de::Visitor<'de> for BackgroundStyleVisitor {
    type Value = BackgroundStyle;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("背景风格字符串（neutral / cool / warm / cover）")
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(BackgroundStyle::parse(v).unwrap_or(BackgroundStyle::Invalid))
    }

    // P2-25：手改配置把 `style = 1` 这类非字符串值写进去时，不能让**整份配置**
    // 解析失败（那样会走「解析失败 → 备份 + 默认值」把用户其它设置全冲掉）。
    // 落到 `Invalid` 由 `Config::validate` 夹回中性并记一条修正日志。
    fn visit_u64<E>(self, _v: u64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(BackgroundStyle::Invalid)
    }

    fn visit_i64<E>(self, _v: i64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(BackgroundStyle::Invalid)
    }

    fn visit_bool<E>(self, _v: bool) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(BackgroundStyle::Invalid)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(BackgroundStyle::Invalid)
    }
}

/// 手改配置写了不认识的风格字符串时**不报错**，落到 [`BackgroundStyle::Invalid`]；
/// 随后由 [`Config::validate`] 夹回中性并给出「背景风格无效，已回落到中性」。
impl<'de> Deserialize<'de> for BackgroundStyle {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_str(BackgroundStyleVisitor)
    }
}

/// 背景浓度（百分比）下限。
pub const BACKGROUND_STRENGTH_MIN_PERCENT: u8 = 0;
/// 背景浓度（百分比）上限。
pub const BACKGROUND_STRENGTH_MAX_PERCENT: u8 = 100;
/// 默认背景浓度（百分比）。
pub const BACKGROUND_STRENGTH_DEFAULT_PERCENT: u8 = 32;
/// 封面模糊纹理透明度（百分比）下限。
pub const BACKGROUND_TEXTURE_OPACITY_MIN_PERCENT: u8 = 0;
/// 封面模糊纹理透明度（百分比）上限。
pub const BACKGROUND_TEXTURE_OPACITY_MAX_PERCENT: u8 = 100;
/// 默认封面模糊纹理透明度（百分比）。
pub const BACKGROUND_TEXTURE_OPACITY_DEFAULT_PERCENT: u8 = 42;

/// 任务栏磨砂背景设置（批次 5）。
///
/// 默认值保持既有观感：材质为透明（不画任何背景），即使切到磨砂也默认不空闲常驻；
/// 底色层与封面模糊纹理层开，纹理透明度 42%、背景浓度 32%、中性风格。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BackgroundConfig {
    /// 背景材质：透明（默认） / 磨砂。
    pub material: BackgroundMaterial,
    /// 没有媒体播放时是否仍保留背景（`false` = 空闲即淡出，默认）。
    pub keep_when_idle: bool,
    /// 是否绘制底色层（半透明风格化底色）。
    pub base_layer: bool,
    /// 是否绘制封面模糊纹理层。
    pub cover_texture: bool,
    /// 封面模糊纹理的透明度百分比，取值 [`BACKGROUND_TEXTURE_OPACITY_MIN_PERCENT`, `BACKGROUND_TEXTURE_OPACITY_MAX_PERCENT`]，默认 [`BACKGROUND_TEXTURE_OPACITY_DEFAULT_PERCENT`]。
    pub texture_opacity: u8,
    /// 背景浓度百分比，取值 [`BACKGROUND_STRENGTH_MIN_PERCENT`, `BACKGROUND_STRENGTH_MAX_PERCENT`]，默认 [`BACKGROUND_STRENGTH_DEFAULT_PERCENT`]。
    pub strength: u8,
    /// 背景风格（中性 / 冷色 / 暖色 / 封面色）。
    pub style: BackgroundStyle,
    /// 是否已经给用户显示过「与任务栏调色工具共存」的提示。
    pub coexist_hint_shown: bool,
}

impl Default for BackgroundConfig {
    fn default() -> Self {
        Self {
            material: BackgroundMaterial::Transparent,
            keep_when_idle: false,
            base_layer: true,
            cover_texture: true,
            texture_opacity: BACKGROUND_TEXTURE_OPACITY_DEFAULT_PERCENT,
            strength: BACKGROUND_STRENGTH_DEFAULT_PERCENT,
            style: BackgroundStyle::Neutral,
            coexist_hint_shown: false,
        }
    }
}

impl BackgroundConfig {
    /// 把越界 / 非法值夹回合法区间，返回是否发生了夹取（供上层记日志）。
    ///
    /// - 非法风格 → 中性；
    /// - `strength` → `[0, 100]`；
    /// - `texture_opacity` → `[0, 100]`。
    pub fn clamp(&mut self) -> bool {
        let before = *self;
        if self.style == BackgroundStyle::Invalid {
            self.style = BackgroundStyle::Neutral;
        }
        self.strength = self
            .strength
            .clamp(BACKGROUND_STRENGTH_MIN_PERCENT, BACKGROUND_STRENGTH_MAX_PERCENT);
        self.texture_opacity = self.texture_opacity.clamp(
            BACKGROUND_TEXTURE_OPACITY_MIN_PERCENT,
            BACKGROUND_TEXTURE_OPACITY_MAX_PERCENT,
        );
        before != *self
    }
}

/// 繁简转换方向（AC-L3）。
///
/// 复用 `meowody-lyrics` 的语义，但在这里另立一份枚举：
/// `core` 不能依赖 `lyrics`（§8.1 的单向依赖），所以由 `app` 做映射。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConversionMode {
    /// 不转换（默认）。
    #[default]
    None,
    /// 简体显示。
    Simplified,
    /// 繁体显示。
    Traditional,
}

impl ConversionMode {
    /// 配置文件里的字符串。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Simplified => "simplified",
            Self::Traditional => "traditional",
        }
    }

    /// 全部取值。
    pub const ALL: [Self; 3] = [Self::None, Self::Simplified, Self::Traditional];

    /// 中文标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "不转换",
            Self::Simplified => "简体",
            Self::Traditional => "繁体",
        }
    }

    /// 解析字符串。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "simplified" | "zh-hans" => Some(Self::Simplified),
            "traditional" | "zh-hant" => Some(Self::Traditional),
            _ => None,
        }
    }
}

/// 频谱样式（六种，默认面积）。
///
/// 兼容：v10 及更早配置里的 `style = "bottom_wave"` 反序列化为 [`SpectrumStyle::Area`]（默认样式），
/// 不改 `spectrum.enabled`；写回时只输出 `"area"`。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SpectrumStyle {
    /// 离散圆角柱。
    Bars,
    /// 连续波形线。
    Wave,
    /// 低分辨率像素柱。
    Pixels,
    /// 以中线镜像的柱。
    Mirror,
    /// 圆点矩阵。
    Dots,
    /// 连续填充的面积曲线（默认）。
    ///
    /// `alias = "bottom_wave"`：只读兼容 v10 的第 7 样式字符串，迁移后归并为默认样式。
    #[default]
    #[serde(alias = "bottom_wave")]
    Area,
}

impl SpectrumStyle {
    /// 全部样式（设置窗口顺序；六种，顺序与 v4 起一致）。
    pub const ALL: [Self; 6] = [
        Self::Bars,
        Self::Wave,
        Self::Pixels,
        Self::Mirror,
        Self::Dots,
        Self::Area,
    ];

    /// 配置文件里的字符串。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bars => "bars",
            Self::Wave => "wave",
            Self::Pixels => "pixels",
            Self::Mirror => "mirror",
            Self::Dots => "dots",
            Self::Area => "area",
        }
    }

    /// 中文标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Bars => "柱状",
            Self::Wave => "波形",
            Self::Pixels => "像素柱",
            Self::Mirror => "镜像",
            Self::Dots => "圆点",
            Self::Area => "面积",
        }
    }

    /// 解析字符串。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "bars" => Some(Self::Bars),
            "wave" => Some(Self::Wave),
            "pixels" => Some(Self::Pixels),
            "mirror" => Some(Self::Mirror),
            "dots" => Some(Self::Dots),
            "area" => Some(Self::Area),
            _ => None,
        }
    }
}

/// 频谱取色来源（默认跟随文字前景色）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SpectrumColorSource {
    /// 跟随当前主题的文字前景色。
    #[default]
    Foreground,
    /// 跟随封面主色；无可用颜色时回落前景色。
    Cover,
}

impl SpectrumColorSource {
    /// 全部取值。
    pub const ALL: [Self; 2] = [Self::Foreground, Self::Cover];

    /// 配置文件里的字符串。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Foreground => "foreground",
            Self::Cover => "cover",
        }
    }

    /// 中文标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Foreground => "跟随文字前景色",
            Self::Cover => "跟随封面取色",
        }
    }

    /// 解析字符串。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "foreground" => Some(Self::Foreground),
            "cover" => Some(Self::Cover),
            _ => None,
        }
    }
}

/// 频谱采集源。实验项失败时由采集层自动回落当前设备。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SpectrumCaptureSource {
    /// 当前默认输出设备的系统混音环回（既有行为）。
    #[default]
    CurrentDevice,
    /// 除 Meowody 自身外所有应用的进程环回。
    AllApps,
    /// 只抓当前媒体应用及其进程树的进程环回（实验项）。
    CurrentMedia,
}

impl SpectrumCaptureSource {
    /// 全部取值。
    pub const ALL: [Self; 3] = [Self::CurrentDevice, Self::AllApps, Self::CurrentMedia];

    /// 配置文件里的字符串。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CurrentDevice => "current-device",
            Self::AllApps => "all-apps",
            Self::CurrentMedia => "current-media",
        }
    }

    /// 中文标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::CurrentDevice => "当前设备（系统混音）",
            Self::AllApps => "所有应用",
            Self::CurrentMedia => "当前媒体应用（实验）",
        }
    }

    /// 解析字符串。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "current-device" => Some(Self::CurrentDevice),
            "all-apps" => Some(Self::AllApps),
            "current-media" => Some(Self::CurrentMedia),
            _ => None,
        }
    }
}

/// 频谱设置（批次 2：样式、柱数、高度、灵敏度、采样率、动态与取色、采集源）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpectrumConfig {
    /// 是否启用频谱。
    pub enabled: bool,
    /// 柱数，取值 [`BAND_COUNT_MIN`, `BAND_COUNT_MAX`]，默认 [`BAND_COUNT_DEFAULT`]。
    pub band_count: u8,
    /// 绘制样式，默认面积（既有观感）。
    pub style: SpectrumStyle,
    /// 显示高度百分比，取值 [`SPECTRUM_HEIGHT_MIN_PERCENT`, `SPECTRUM_HEIGHT_MAX_PERCENT`]。
    pub height_percent: u8,
    /// 灵敏度百分比，取值 [`SPECTRUM_SENSITIVITY_MIN_PERCENT`, `SPECTRUM_SENSITIVITY_MAX_PERCENT`]。
    pub sensitivity_percent: u8,
    /// 采样/刷新频率（Hz），取值 [`SPECTRUM_SAMPLE_HZ_MIN`, `SPECTRUM_SAMPLE_HZ_MAX`]。
    pub sample_hz: u8,
    /// 相对增益：按近期峰值自动抬升安静曲目，默认关闭（既有观感）。
    pub relative_gain: bool,
    /// 取色来源，默认文字前景色。
    pub color_source: SpectrumColorSource,
    /// 采集源，默认当前设备。
    pub capture_source: SpectrumCaptureSource,
}

impl Default for SpectrumConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            band_count: BAND_COUNT_DEFAULT,
            style: SpectrumStyle::Area,
            height_percent: SPECTRUM_HEIGHT_DEFAULT_PERCENT,
            sensitivity_percent: SPECTRUM_SENSITIVITY_DEFAULT_PERCENT,
            sample_hz: SPECTRUM_SAMPLE_HZ_DEFAULT,
            relative_gain: false,
            color_source: SpectrumColorSource::Foreground,
            capture_source: SpectrumCaptureSource::CurrentDevice,
        }
    }
}

/// 歌词文本处理设置（批次 1）。
///
/// 这些开关都只影响**显示文本**，默认值与既有观感对齐：
/// - 署名过滤默认开（既有行为）；
/// - 占位文本过滤默认开（「暂无歌词」等不显示，纯音乐提示行单独保留）；
/// - 纯假名括号注音默认隐藏（既有行为）；
/// - 所有括号内标注默认**不**隐藏（新增能力，默认关闭以免改变原歌词）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LyricsTextConfig {
    /// 过滤制作人员/版权署名行（总开关）。
    pub filter_credits: bool,
    /// 过滤「暂无歌词」「歌词制作中」「instrumental」等占位行。
    pub filter_placeholders: bool,
    /// 隐藏纯假名括号注音（例如 `（きゅん）`）。
    pub hide_kana_annotations: bool,
    /// 隐藏所有括号内标注（`()` `（）` `[]` `【】` 等）。默认关闭。
    pub hide_bracket_annotations: bool,
}

impl Default for LyricsTextConfig {
    fn default() -> Self {
        Self {
            filter_credits: true,
            filter_placeholders: true,
            hide_kana_annotations: true,
            hide_bracket_annotations: false,
        }
    }
}

/// 在线歌词源 ID：网易云音乐（默认开）。
pub const LYRICS_SOURCE_NETEASE: &str = "netease";
/// 在线歌词源 ID：QQ 音乐（默认开）。
pub const LYRICS_SOURCE_QQ: &str = "qq";
/// 在线歌词源 ID：酷狗音乐（默认关，可在设置手动开启）。
pub const LYRICS_SOURCE_KUGOU: &str = "kugou";
/// 在线歌词源 ID：汽水音乐（默认关，可在设置手动开启）。
pub const LYRICS_SOURCE_SODA: &str = "soda";

/// 多源在线取词规则（对应 AF `OnlineRule`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LyricsOnlineRule {
    /// 默认：播放源亲和 + 逐字优先 + 提前收口。
    #[default]
    Default,
    /// 按顺序逐个尝试，直到拿到可用正文。
    Sequential,
    /// 并行请求、按优先级顺序采纳。
    ParallelOrdered,
    /// 并行请求、首个可用结果胜出。
    ParallelFirstAvailable,
}

/// 本地歌词库模式（三级；对应 AF `LocalMode`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LyricsLocalMode {
    /// 关闭本地库。
    Disabled,
    /// 仅在线没有正文时用本地兜底。
    #[default]
    FallbackOnly,
    /// 高置信本地结果优先于在线。
    First,
}

/// 在线歌词源设置（歌词升级 L2/L6）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LyricsSourcesConfig {
    /// 启用的来源 ID 列表；默认只开网易云 + QQ，酷狗/汽水需手动开启。
    pub enabled: Vec<String>,
    /// 手动优先级（来源 ID，从高到低；空 = 默认注册顺序）。
    pub priority: Vec<String>,
    /// 多源在线规则。
    pub online_rule: LyricsOnlineRule,
    /// 逐字优先（有逐字的高分结果优先于纯 LRC）。
    pub prefer_word_by_word: bool,
}

impl Default for LyricsSourcesConfig {
    fn default() -> Self {
        Self {
            enabled: vec![LYRICS_SOURCE_NETEASE.to_owned(), LYRICS_SOURCE_QQ.to_owned()],
            priority: Vec::new(),
            online_rule: LyricsOnlineRule::Default,
            prefer_word_by_word: true,
        }
    }
}

/// 本地歌词库设置（歌词升级 L4/L6）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LyricsLocalConfig {
    /// 本地歌词目录列表（递归扫描；空 = 不扫描）。
    pub directories: Vec<String>,
    /// 本地库模式（关闭 / 仅兜底 / 优先）。
    pub mode: LyricsLocalMode,
}

impl Default for LyricsLocalConfig {
    fn default() -> Self {
        Self {
            directories: Vec::new(),
            mode: LyricsLocalMode::FallbackOnly,
        }
    }
}

/// 双语显示设置（歌词升级 L4/L6）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LyricsBilingualConfig {
    /// 译文与音译并存（两者都有时都可作为独立第二行候选；关 = 旧的互斥单选）。
    pub keep_translation_with_romanization: bool,
}

impl Default for LyricsBilingualConfig {
    fn default() -> Self {
        Self {
            keep_translation_with_romanization: true,
        }
    }
}

/// 歌词设置（FR-5 / AC-NF7.4）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LyricsConfig {
    /// 是否显示歌词。
    pub enabled: bool,
    /// **完全离线模式**（AC-NF7.4）：开启后连歌词也不检索网络。
    ///
    /// 与 `enabled` 是两件事：`enabled=false` 是不显示，
    /// `offline=true` 是显示但不联网（只用本地已有内容）。
    pub offline: bool,
    /// 繁简转换方向（AC-L3）。
    pub conversion: ConversionMode,
    /// 文本过滤/隐藏开关（批次 1）。
    pub text: LyricsTextConfig,
    /// 逐字擦亮与配色（批次 3a）。
    pub karaoke: LyricsKaraokeConfig,
    /// 对齐与居中（批次 3b）。
    pub layout: LyricsLayoutConfig,
    /// 组件间距与微调（批次 4a）。
    pub spacing: LyricsSpacingConfig,
    /// 整列位移动画（批次 4b）。
    pub motion: LyricsMotionConfig,
    /// 无歌词结果是否跨重启缓存（批次 6）。默认开，减少重复检索。
    pub cache_no_lyrics: bool,
    /// 悬停媒体条时是否显示「当前时间 / 总时长」（v10）。默认关、不常驻。
    pub hover_time: bool,
    /// 在线歌词源设置（v15）。
    pub sources: LyricsSourcesConfig,
    /// 本地歌词库设置（v15）。
    pub local: LyricsLocalConfig,
    /// 双语显示设置（v15）。
    pub bilingual: LyricsBilingualConfig,
    /// 失败重试预算（v15）：0 = 使用默认上限 10 次；更大值夹到 10。
    pub retry_budget: u8,
    /// 歌词 v2 管线本地灰度开关（v15）：默认开；关 = 回退旧版单源取词路径（仅本地回退，无远程配置）。
    pub pipeline_v2: bool,
}

// `LyricsConfig::default` 必须手写：derive 会给 `enabled = false`，
// 而用户装上就应该能看见歌词，缺省必须是开着的。
impl Default for LyricsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            offline: false,
            conversion: ConversionMode::None,
            text: LyricsTextConfig::default(),
            karaoke: LyricsKaraokeConfig::default(),
            layout: LyricsLayoutConfig::default(),
            spacing: LyricsSpacingConfig::default(),
            motion: LyricsMotionConfig::default(),
            cache_no_lyrics: true,
            hover_time: false,
            sources: LyricsSourcesConfig::default(),
            local: LyricsLocalConfig::default(),
            bilingual: LyricsBilingualConfig::default(),
            retry_budget: 0,
            pipeline_v2: true,
        }
    }
}

impl SpectrumConfig {
    /// 把越界值夹回合法区间，并返回是否发生了夹取（供上层记日志）。
    pub fn clamp(&mut self) -> bool {
        let before = (
            self.band_count,
            self.height_percent,
            self.sensitivity_percent,
            self.sample_hz,
        );
        self.band_count = self.band_count.clamp(BAND_COUNT_MIN, BAND_COUNT_MAX);
        self.height_percent = self
            .height_percent
            .clamp(SPECTRUM_HEIGHT_MIN_PERCENT, SPECTRUM_HEIGHT_MAX_PERCENT);
        self.sensitivity_percent = self
            .sensitivity_percent
            .clamp(SPECTRUM_SENSITIVITY_MIN_PERCENT, SPECTRUM_SENSITIVITY_MAX_PERCENT);
        self.sample_hz = self.sample_hz.clamp(SPECTRUM_SAMPLE_HZ_MIN, SPECTRUM_SAMPLE_HZ_MAX);
        before
            != (
                self.band_count,
                self.height_percent,
                self.sensitivity_percent,
                self.sample_hz,
            )
    }
}

/// 歌词对齐方式（批次 3b）。默认左对齐，保持旧观感。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LyricAlignment {
    /// 居中对齐。
    Center,
    /// 左对齐（既有观感，默认）。
    #[default]
    Left,
    /// 右对齐。
    Right,
}

impl LyricAlignment {
    /// 全部取值（设置窗口顺序：居中 / 左对齐 / 右对齐）。
    pub const ALL: [Self; 3] = [Self::Center, Self::Left, Self::Right];

    /// 配置文件里的字符串。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Center => "center",
            Self::Left => "left",
            Self::Right => "right",
        }
    }

    /// 中文标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Center => "居中",
            Self::Left => "左对齐",
            Self::Right => "右对齐",
        }
    }

    /// 解析字符串。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "center" | "centre" => Some(Self::Center),
            "left" | "start" => Some(Self::Left),
            "right" | "end" => Some(Self::Right),
            _ => None,
        }
    }
}

/// 歌词墨色预设（批次 3a 引入；2026-12-24 用户裁决：媒体条颜色与应用深/浅主题
/// **彻底解耦** —— 颜色唯一来源是歌词页本身，因此移除了原「跟随主题」（`Theme`）
/// 档，只保留具名颜色（原有六色 + v2.5.0 新增六色）。旧配置文件里的 `"theme"`
/// 由 serde `alias` 归并为 [`LyricColorPreset::White`]（保持深色主题观感），
/// 见 [`CONFIG_VERSION`] v12 迁移说明。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LyricColorPreset {
    /// 纯白（默认；也是旧「跟随主题」在深色主题下的观感）。
    #[default]
    #[serde(alias = "theme")]
    White,
    /// 暖金。
    WarmGold,
    /// 天蓝。
    SkyBlue,
    /// 樱粉。
    Rose,
    /// 薄荷绿。
    Mint,
    /// 近黑。
    Black,
    /// 暖橙。
    WarmOrange,
    /// 珊瑚。
    Coral,
    /// 薰衣草。
    Lavender,
    /// 青柠。
    Lime,
    /// 米白。
    Cream,
    /// 雾蓝。
    MistBlue,
}

impl LyricColorPreset {
    /// 全部取值（设置窗口顺序）。
    pub const ALL: [Self; 12] = [
        Self::White,
        Self::WarmGold,
        Self::SkyBlue,
        Self::Rose,
        Self::Mint,
        Self::Black,
        Self::WarmOrange,
        Self::Coral,
        Self::Lavender,
        Self::Lime,
        Self::Cream,
        Self::MistBlue,
    ];

    /// 配置文件里的字符串。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::White => "white",
            Self::WarmGold => "warm-gold",
            Self::SkyBlue => "sky-blue",
            Self::Rose => "rose",
            Self::Mint => "mint",
            Self::Black => "black",
            Self::WarmOrange => "warm-orange",
            Self::Coral => "coral",
            Self::Lavender => "lavender",
            Self::Lime => "lime",
            Self::Cream => "cream",
            Self::MistBlue => "mist-blue",
        }
    }

    /// 中文标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::White => "白色",
            Self::WarmGold => "暖金",
            Self::SkyBlue => "天蓝",
            Self::Rose => "樱粉",
            Self::Mint => "薄荷",
            Self::Black => "黑色",
            Self::WarmOrange => "暖橙",
            Self::Coral => "珊瑚",
            Self::Lavender => "薰衣草",
            Self::Lime => "青柠",
            Self::Cream => "米白",
            Self::MistBlue => "雾蓝",
        }
    }

    /// 预设 RGB。
    pub const fn rgb(self) -> [u8; 3] {
        match self {
            Self::White => [0xFF, 0xFF, 0xFF],
            Self::WarmGold => [0xFF, 0xD1, 0x66],
            Self::SkyBlue => [0x7C, 0xC4, 0xFF],
            Self::Rose => [0xFF, 0x9B, 0xB3],
            Self::Mint => [0x7C, 0xE0, 0xC0],
            Self::Black => [0x1C, 0x1C, 0x1C],
            Self::WarmOrange => [0xFF, 0xB0, 0x66],
            Self::Coral => [0xFF, 0x8F, 0x8F],
            Self::Lavender => [0xC7, 0xA6, 0xFF],
            Self::Lime => [0xB7, 0xE9, 0x8A],
            Self::Cream => [0xFF, 0xF0, 0xD2],
            Self::MistBlue => [0xA9, 0xC4, 0xF5],
        }
    }

    /// 解析字符串。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "white" => Some(Self::White),
            "warm-gold" => Some(Self::WarmGold),
            "sky-blue" => Some(Self::SkyBlue),
            "rose" => Some(Self::Rose),
            "mint" => Some(Self::Mint),
            "black" => Some(Self::Black),
            "warm-orange" => Some(Self::WarmOrange),
            "coral" => Some(Self::Coral),
            "lavender" => Some(Self::Lavender),
            "lime" => Some(Self::Lime),
            "cream" => Some(Self::Cream),
            "mist-blue" => Some(Self::MistBlue),
            _ => None,
        }
    }
}

/// 逐字擦亮设置（批次 3a）。默认开启，保持旧有 YRC 有逐字数据时擦亮的行为。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LyricsKaraokeConfig {
    /// 逐字擦亮总开关。
    pub enabled: bool,
    /// 单字内柔和过渡带宽度（占一个字号 em 的百分比，0 = 整字硬切）。
    pub feather_percent: u8,
    /// 已唱层颜色预设。
    ///
    /// 批次 8 解耦：颜色不随应用主题变化，具名色即最终观感
    /// （默认白色保持旧「跟随主题」在深色主题下的观感）。
    pub lit_color: LyricColorPreset,
    /// 未唱层颜色预设。
    ///
    /// 批次 8 解耦：同 [`LyricsKaraokeConfig::lit_color`]。
    pub rest_color: LyricColorPreset,
    /// 已唱层不透明度（百分比，0–100；100 = 满强度）。
    ///
    /// 批次 8 解耦后不再有「跟随主题」：实际 alpha = `round(255 × 百分比 / 100)`。
    /// 默认 100 恰好等于旧「主题已唱层强度」（满 alpha）。
    pub lit_opacity: u8,
    /// 未唱层不透明度（百分比，0–100；100 = 满强度）。
    ///
    /// 批次 8 解耦后不再有「跟随主题」：实际 alpha = `round(255 × 百分比 / 100)`。
    /// 默认 80（≈ alpha 204）恰好等于旧「主题未唱层强度」在深浅两个主题下的观感。
    pub rest_opacity: u8,
}

impl Default for LyricsKaraokeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            feather_percent: KARAOKE_FEATHER_DEFAULT_PERCENT,
            lit_color: LyricColorPreset::White,
            rest_color: LyricColorPreset::White,
            lit_opacity: 100,
            rest_opacity: 80,
        }
    }
}

/// 歌词对齐与居中设置（批次 3b）。默认左对齐、不改变既有布局。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LyricsLayoutConfig {
    /// 对齐方式（居中 / 左对齐 / 右对齐）。
    pub alignment: LyricAlignment,
    /// 仅在左 / 右对齐的基础上，让最后一句在**两行之间（交叉轴）**居中；
    /// 主轴仍按 `alignment`（左 / 右）对齐，不再把末句在整个歌词槽的主轴上居中。
    /// `alignment = Center` 时每一句本来就居中；本项不会再覆盖 Center 把非末句改成左对齐。
    pub center_last_only: bool,
    /// 进入 / 退出居中时的柔和过渡开关。
    pub animate_centering: bool,
}

impl Default for LyricsLayoutConfig {
    fn default() -> Self {
        Self {
            alignment: LyricAlignment::Left,
            center_last_only: false,
            animate_centering: true,
        }
    }
}

/// 逐字擦亮过渡带宽度下限（百分比，0 = 整字硬切）。
pub const KARAOKE_FEATHER_MIN_PERCENT: u8 = 0;
/// 逐字擦亮过渡带宽度上限（百分比；50% 已足够宽，再大会糊成一片）。
pub const KARAOKE_FEATHER_MAX_PERCENT: u8 = 50;
/// 逐字擦亮过渡带默认宽度（约一个字的十分之一）。
pub const KARAOKE_FEATHER_DEFAULT_PERCENT: u8 = 10;

/// 柱数下限（C-11）。
pub const BAND_COUNT_MIN: u8 = 9;
/// 柱数上限（C-11）。
pub const BAND_COUNT_MAX: u8 = 32;
/// 柱数默认值（C-11）。
pub const BAND_COUNT_DEFAULT: u8 = 14;
/// 频谱显示高度下限（百分比）。
pub const SPECTRUM_HEIGHT_MIN_PERCENT: u8 = 30;
/// 频谱显示高度上限（百分比）。
pub const SPECTRUM_HEIGHT_MAX_PERCENT: u8 = 100;
/// 频谱显示高度默认值（百分比）。
pub const SPECTRUM_HEIGHT_DEFAULT_PERCENT: u8 = 100;
/// 频谱灵敏度下限（百分比）。
pub const SPECTRUM_SENSITIVITY_MIN_PERCENT: u8 = 10;
/// 频谱灵敏度上限（百分比）。
pub const SPECTRUM_SENSITIVITY_MAX_PERCENT: u8 = 150;
/// 频谱灵敏度默认值（百分比）。
pub const SPECTRUM_SENSITIVITY_DEFAULT_PERCENT: u8 = 100;
/// 频谱采样频率下限（Hz）。
pub const SPECTRUM_SAMPLE_HZ_MIN: u8 = 5;
/// 频谱采样频率上限（Hz）。
pub const SPECTRUM_SAMPLE_HZ_MAX: u8 = 30;
/// 频谱采样频率默认值（Hz）。
pub const SPECTRUM_SAMPLE_HZ_DEFAULT: u8 = 20;

/// 诊断设置（AC-NF1.6：诊断页可分别关闭；这里先做总闸，逐项在设置窗口里）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiagnosticsConfig {
    /// 是否启用后台诊断采集（关闭后不再做周期性的诊断统计）。
    pub enabled: bool,
    /// 是否把诊断信息打进日志。
    pub to_log: bool,
}

impl Default for DiagnosticsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            to_log: true,
        }
    }
}

/// 全局快捷键设置（批次 6）。
///
/// 默认关：不占用系统热键，不改变既有使用习惯。打开后启用内置的一组固定组合键
/// （播放/暂停、上一首、下一首、显示/隐藏媒体条）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeysConfig {
    /// 全局快捷键总开关。
    pub enabled: bool,
}

/// 媒体条场景（v10）。只保留「静水」；旧配置里的 `"nightflight"` / `"daylight"`
/// 通过 serde `alias` 反序列化为 [`MediaBarScene::Stillwater`]，保证旧配置能正常加载。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MediaBarScene {
    /// 静水（默认）：透明底 + 封面柔光。
    #[default]
    #[serde(alias = "nightflight", alias = "daylight")]
    Stillwater,
}

impl MediaBarScene {
    /// 全部场景（设置页顺序）。
    pub const ALL: [Self; 1] = [Self::Stillwater];

    /// 配置文件里的字符串。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stillwater => "stillwater",
        }
    }

    /// 中文标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stillwater => "静水",
        }
    }

    /// 解析字符串。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "stillwater" => Some(Self::Stillwater),
            _ => None,
        }
    }
}

/// 媒体条美化设置（静水：场景与封面柔光）。
///
/// 旧配置里的 `lyric_shroud` 键已随歌词护罩功能一并删除：serde 默认忽略未知字段，
/// 读取旧文件不报错，写回时也不再出现。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaBarConfig {
    /// 媒体条场景，默认静水。
    pub scene: MediaBarScene,
    /// 封面柔光（静水）。默认开。
    pub cover_glow: bool,
}

impl Default for MediaBarConfig {
    fn default() -> Self {
        Self {
            scene: MediaBarScene::Stillwater,
            cover_glow: true,
        }
    }
}

/// 「播放来源」的自动选择模式（v14；通用 SMTC 会话，不含任何播放器专用语义）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum SourceSelectionMode {
    /// 默认：优先正在播放的最近活动会话；否则保持当前或任选可用项。
    #[default]
    Automatic,
    /// 最近加入目录的会话优先（不管是否正在播放）。
    LatestSession,
    /// 优先指定来源应用（归一化后的 `source_id`，如 `cloudmusic`）；无匹配时回退自动。
    PreferredApplication { source_id: String },
}

/// 「播放来源」策略配置（v14 · S6）。
///
/// 白名单关闭（`whitelist_enabled = false`）时不过滤任何来源；开启时只允许
/// `allowed_sources` 中的来源，空列表表示禁止全部来源。手选来源按归一化后的
/// `source_id` 持久化，重启后匹配到该来源时自动恢复手选；切换选择模式或清除手选会写回 `None`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaSourcesConfig {
    /// 自动选择模式。
    pub selection: SourceSelectionMode,
    /// 是否启用来源白名单。
    pub whitelist_enabled: bool,
    /// 白名单允许的来源（`source_id`，原始大小写也接受，比较时归一化）。
    pub allowed_sources: Vec<String>,
    /// 手选的来源（归一化后的 `source_id`）；`None` 表示按自动选择模式决定。
    pub manual_source: Option<String>,
}

impl Default for MediaSourcesConfig {
    fn default() -> Self {
        Self {
            selection: SourceSelectionMode::Automatic,
            whitelist_enabled: false,
            allowed_sources: Vec::new(),
            manual_source: None,
        }
    }
}

/// 全部配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// 配置版本（迁移用）。
    ///
    /// **缺失时按 0 读**，不是按 [`CONFIG_VERSION`]：这个字段存在之前写出的文件
    /// 一律是 v0，必须经过 [`Config::migrate`] 才能当成当前版本来用。
    /// 若当成当前版本，将来加字段时那些文件就会被静默按「已是最新」处理，
    /// 新字段永远是默认值而不会有迁移日志。
    #[serde(default = "absent_version")]
    pub version: u32,
    /// 媒体条是否可见（托盘菜单的勾选状态也写这里，重启后保持）。
    pub visible: bool,
    /// 目标显示器 DeviceID（AC-MD2.4：**存 DeviceID，不存序号**）。
    ///
    /// 空串与 `None` 等价（都表示「没有偏好，用主屏」）。
    pub target_device: String,
    /// 主题档位。
    pub theme: ThemeMode,
    /// 任务栏磨砂背景设置（批次 5）。
    pub background: BackgroundConfig,
    /// 频谱设置。
    pub spectrum: SpectrumConfig,
    /// 歌词设置。
    pub lyrics: LyricsConfig,
    /// 诊断设置。
    pub diagnostics: DiagnosticsConfig,
    /// 歌词当前行字号（Epx，96dpi 基准）。取值 [`LYRIC_CUR_EPX_MIN`, `LYRIC_CUR_EPX_MAX`]。
    ///
    /// 下一行字号恒为 `lyric_cur_epx − LYRIC_NEXT_DELTA_EPX`（3 Epx 差，v1.11.1 用户反馈）。
    pub lyric_cur_epx: u8,
    /// 是否按任务栏图标占用做避让。
    ///
    /// **关掉后恒用最长档**（480 Epx），不再随图标占用缩短媒体条——用户裁决「不想要
    /// 动态避让、永远占满」时用。默认开着（v0.4 行为）。
    pub avoid_icons: bool,
    /// 全局快捷键设置（批次 6）。
    pub hotkeys: HotkeysConfig,
    /// 媒体条美化设置（v10）。
    pub media_bar: MediaBarConfig,
    /// 设置窗口背景档位（v13：玻璃 / 磨砂 / 不透明，默认磨砂）。
    pub settings_backdrop: SettingsBackdrop,
    /// 播放来源选择策略与白名单（v14 · v2.7.0 S6）。
    pub media_sources: MediaSourcesConfig,
}

/// 配置里没写 `version` 时的取值：**0**（见 [`Config::version`] 的说明）。
fn absent_version() -> u32 {
    0
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            visible: true,
            target_device: String::new(),
            theme: ThemeMode::Auto,
            background: BackgroundConfig::default(),
            spectrum: SpectrumConfig::default(),
            lyrics: LyricsConfig::default(),
            diagnostics: DiagnosticsConfig::default(),
            lyric_cur_epx: LYRIC_CUR_EPX_DEFAULT,
            avoid_icons: true,
            hotkeys: HotkeysConfig::default(),
            media_bar: MediaBarConfig::default(),
            settings_backdrop: SettingsBackdrop::default(),
            media_sources: MediaSourcesConfig::default(),
        }
    }
}

/// 迁移结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Migration {
    /// 版本已经是当前版本，什么都没改。
    UpToDate,
    /// 从旧版本升级，`steps` 是每一步的说明（上层逐条记日志）。
    Upgraded { from: u32, steps: Vec<String> },
    /// 文件版本**比程序新**：不认识，原文件不写回，本会话按**已解析的配置值**运行。
    Newer { from: u32 },
}

impl Migration {
    /// 是否需要把文件写回（只有升级过才需要）。
    pub fn needs_rewrite(&self) -> bool {
        matches!(self, Self::Upgraded { .. })
    }

    /// 一句话摘要（日志用）。
    pub fn summary(&self) -> String {
        match self {
            Self::UpToDate => format!("配置版本 {CONFIG_VERSION}，无需迁移"),
            Self::Upgraded { from, steps } => {
                format!("配置从 v{from} 升级到 v{CONFIG_VERSION}：{}", steps.join("；"))
            }
            Self::Newer { from } => {
                format!("配置文件版本 v{from} 比程序支持的 v{CONFIG_VERSION} 新，保留原文件并按已解析配置运行")
            }
        }
    }
}

/// 把 `*value` 夹到 `[min, max]`；夹动了返回 `Some(新值)`，没动返回 `None`。
///
/// 返回新值而不是 `bool`，是为了让调用方的日志能写上**夹之后**的真值 ——
/// 否则日志里拿字段现值时，是夹前还是夹后全靠调用顺序撑着，很容易写错。
fn clamp_u8(value: &mut u8, min: u8, max: u8) -> Option<u8> {
    let clamped = (*value).clamp(min, max);
    if clamped == *value {
        None
    } else {
        *value = clamped;
        Some(clamped)
    }
}

impl Config {
    /// 迁移到当前版本。
    ///
    /// 规则：
    /// - 文件版本 > 当前版本 ⇒ [`Migration::Newer`]，**不覆盖**（可能是用户降级了程序，
    ///   覆盖会丢掉他新版本里的设置）；
    /// - 文件版本 < 当前版本 ⇒ 逐版本执行迁移步骤；
    /// - 相等 ⇒ [`Migration::UpToDate`]。
    pub fn migrate(&mut self) -> Migration {
        let from = self.version;
        if from == CONFIG_VERSION {
            return Migration::UpToDate;
        }
        if from > CONFIG_VERSION {
            return Migration::Newer { from };
        }

        let mut steps = Vec::new();
        let mut at = from;
        while at < CONFIG_VERSION {
            match at {
                // 将来加版本时在这里插入分支，例如：
                // 0 => { self.some_new_field = default; steps.push("v0→v1：新增 some_new_field".into()); }
                0 => {
                    // v0（没有 version 字段的文件）与 v1 的差别：v1 之前没有 `visible`，
                    // 缺失时 serde 已经补成 `true`，所以这里只需记一笔。
                    steps.push("v0→v1：补齐缺失字段（visible 默认 true）".into());
                }
                1 => {
                    // v1→v2：`orientation` 档位已删除（用户裁决：方向永远自动跟任务栏）。
                    // 旧文件里若写着 `force-horizontal`，它会被 serde 当成未知字段忽略
                    // （`deny_unknown_fields` 没开），这里只需告诉用户「档位没了」，
                    // 免得他以为设置被吃掉了。
                    steps.push("v1→v2：删除 orientation 档位（方向改为自动跟随任务栏）".into());
                }
                2 => {
                    // v2→v3：新增外观可调项。这些字段都带 `#[serde(default)]`，旧文件里
                    // 当前仍保留的项缺失时由 serde 补默认值（歌词 19 / 避让开），
                    // 这里只需记一笔让用户知道「新设置出现了，用的是默认值」。
                    steps.push("v2→v3：新增外观可调项（歌词字号、图标避让开关、seek 步长，均取默认值）".into());
                }
                3 => {
                    // v3→v4：新增文本处理开关，旧文件缺失时由 serde 补默认值
                    // （署名/占位过滤开、假名注音隐藏开、括号隐藏关，保持既有观感）。
                    steps.push("v3→v4：新增歌词文本处理开关（署名/占位过滤、假名注音/括号隐藏，均取默认值）".into());
                }
                4 => {
                    // v4→v5：新增频谱样式与采样设置，保持既有面积 / 100% / 100% / 20Hz / 前景色 / 当前设备。
                    steps.push(
                        "v4→v5：新增频谱样式与采样设置（面积样式、高度/灵敏度 100%、20Hz、相对增益关、前景取色、当前设备）".into(),
                    );
                }
                5 => {
                    // v5→v6：批次 3 歌词文字层。默认居中/右对齐关闭、左对齐；擦亮总开关开、
                    // 柔和过渡 10%、墨色跟随主题，尽量保持旧观感。
                    steps.push(
                        "v5→v6：新增歌词逐字擦亮与居中设置（擦亮开、过渡带 10%、墨色跟随主题，左对齐、仅末句居中关）"
                            .into(),
                    );
                }
                6 => {
                    // v6→v7：批次 4 间距与整列动画。默认均衡档（与 v6 几何逐像素一致）、
                    // 固定歌词框自动、下一行错开 2、封面留白 2、渐隐带 24；整列动画开、标准时长。
                    steps.push(
                        "v6→v7：新增组件间距与整列动画设置（均衡档、歌词框自动、下一行错开 2、封面留白 2、渐隐带 24、动画开、标准时长，均取默认值）"
                            .into(),
                    );
                }
                7 => {
                    // v7→v8：批次 5 任务栏磨砂背景。默认材质透明（不改变既有观感）、
                    // 空闲不显示、底色层与封面模糊纹理层开、纹理透明度 42%、背景浓度 32%、
                    // 中性风格、共存提示未显示 —— 旧文件缺 `[background]` 时由 serde 补默认值。
                    steps.push(
                        "v7→v8：新增任务栏磨砂背景设置（材质透明、空闲不显示、底色层与封面模糊纹理层开、纹理透明度 42%、背景浓度 32%、中性风格；共存提示未显示）"
                            .into(),
                    );
                }
                8 => {
                    // v8→v9：批次 6 附加项。全局快捷键默认关、无歌词结果缓存默认开 ——
                    // 旧文件缺字段时由 serde 补默认值，这里记一笔让用户知道新开关出现了。
                    steps.push("v8→v9：新增批次 6 附加项设置（全局快捷键关、无歌词结果缓存开，均取默认值）".into());
                }
                9 => {
                    // v9→v10：媒体条美化（静水场景、封面柔光、悬停显示时间）。
                    // 只记日志：新字段由 serde 补默认值，旧字段一个都不重算、不迁移、不夹取。
                    steps.push("v9→v10：新增媒体条场景与悬停显示时间等新字段（取默认值，不改旧设置）".into());
                }
                10 => {
                    // v10→v11：旧第 7 频谱样式归并为默认面积样式。
                    // 旧 `style = "bottom_wave"` 在反序列化时已由 `SpectrumStyle::Area` 的
                    // `alias` 归并；`spectrum.enabled` 保持原值（不重置、不改写其它旧字段），
                    // 这里只记一笔日志。
                    steps.push("v10→v11：旧版第 7 频谱样式归并为默认面积样式（其余设置不变）".into());
                }
                11 => {
                    // v11→v12：批次 8 媒体条颜色与应用主题彻底解耦。
                    // 旧 `lit_color = "theme"` 在反序列化时已由 `LyricColorPreset::White`
                    // 的 `alias` 归并为白色；不透明度从「跟随主题的缩放系数（可缺省）」
                    // 变为「绝对百分比（必有值）」——旧文件里缺省的两层不透明度由
                    // `Default` 补为 100 / 80（恰好等于旧「跟随主题」观感）；显式写过
                    // 数字的原值保留（不再相对主题 alpha 缩放，观感可能略有变化）。
                    steps.push(
                        "v11→v12：歌词页颜色与主题解耦（旧「跟随主题」颜色归并为白色，两层不透明度改为绝对百分比、缺省补 100%/80%，其余设置不变）"
                            .into(),
                    );
                }
                12 => {
                    // v12→v13：设置窗口背景三档（玻璃 / 磨砂 / 不透明）。旧文件缺字段时由
                    // serde 补默认值「磨砂」；其余设置一个都不动。
                    steps.push("v12→v13：新增设置窗口背景档位（玻璃 / 磨砂 / 不透明，默认磨砂）".into());
                }
                13 => {
                    // v13→v14：SMTC 多会话「播放来源」策略。旧文件缺字段时由 serde 补默认值
                    // （自动选择、不过滤任何来源）；手选来源保存在 [media_sources].manual_source。
                    steps.push("v13→v14：新增播放来源选择策略与白名单（默认自动、不过滤任何来源）".into());
                }
                14 => {
                    // v14→v15：歌词子系统升级。旧文件缺字段时由 serde 补默认值：
                    // 在线源默认启用网易云 + QQ（酷狗/汽水默认关）、默认规则、逐字优先开、
                    // 本地目录为空、译文+音译并存开、重试预算 0（= 默认上限 10）、v2 管线开。
                    steps.push(
                        "v14→v15：新增歌词多源/本地库/双语/重试预算/管线灰度设置（默认网易云+QQ，酷狗/汽水关，其余取默认值）".into(),
                    );
                }
                other => {
                    // 走到这里说明迁移表漏了一档：不静默跳过，明确记下来。
                    steps.push(format!("v{other}→v{}：无已知迁移步骤，按默认值补齐", other + 1));
                }
            }
            at += 1;
        }
        self.version = CONFIG_VERSION;
        Migration::Upgraded { from, steps }
    }

    /// 校验并夹取越界值；返回每一处修正的说明。
    ///
    /// **不做静默修正**：每一处都返回文字，由上层记日志（用户手改配置出错时要看得见）。
    pub fn validate(&mut self) -> Vec<String> {
        let mut fixes = Vec::new();

        // 频谱下面几个数值字段分别记一条，方便用户知道具体哪项被改。
        let before_spectrum = self.spectrum;
        let _ = self.spectrum.clamp();
        if before_spectrum.band_count != self.spectrum.band_count {
            fixes.push(format!(
                "频谱柱数越界，已夹到 [{BAND_COUNT_MIN}, {BAND_COUNT_MAX}]，现值 {}",
                self.spectrum.band_count
            ));
        }
        if before_spectrum.height_percent != self.spectrum.height_percent {
            fixes.push(format!(
                "频谱高度越界，已夹到 [{SPECTRUM_HEIGHT_MIN_PERCENT}, {SPECTRUM_HEIGHT_MAX_PERCENT}]%，现值 {}",
                self.spectrum.height_percent
            ));
        }
        if before_spectrum.sensitivity_percent != self.spectrum.sensitivity_percent {
            fixes.push(format!(
                "频谱灵敏度越界，已夹到 [{SPECTRUM_SENSITIVITY_MIN_PERCENT}, {SPECTRUM_SENSITIVITY_MAX_PERCENT}]%，现值 {}",
                self.spectrum.sensitivity_percent
            ));
        }
        if before_spectrum.sample_hz != self.spectrum.sample_hz {
            fixes.push(format!(
                "频谱采样频率越界，已夹到 [{SPECTRUM_SAMPLE_HZ_MIN}, {SPECTRUM_SAMPLE_HZ_MAX}]Hz，现值 {}",
                self.spectrum.sample_hz
            ));
        }

        // `target_device` 去掉首尾空白：DeviceID 里不会有空格，
        // 但手改配置时很容易带上。
        let trimmed = self.target_device.trim().to_string();
        if trimmed != self.target_device {
            fixes.push("目标显示器 DeviceID 含首尾空白，已去除".into());
            self.target_device = trimmed;
        }

        // A-6 四个外观可调项：越界一律夹回并记一笔（不静默）。
        if let Some(now) = clamp_u8(&mut self.lyric_cur_epx, LYRIC_CUR_EPX_MIN, LYRIC_CUR_EPX_MAX) {
            fixes.push(format!(
                "歌词字号越界，已夹到 [{LYRIC_CUR_EPX_MIN}, {LYRIC_CUR_EPX_MAX}]，现值 {now}"
            ));
        }
        // 批次 3a：过渡带宽度与两层不透明度越界时夹回并记一笔。
        if let Some(now) = clamp_u8(
            &mut self.lyrics.karaoke.feather_percent,
            KARAOKE_FEATHER_MIN_PERCENT,
            KARAOKE_FEATHER_MAX_PERCENT,
        ) {
            fixes.push(format!(
                "擦亮过渡带宽度越界，已夹到 [{KARAOKE_FEATHER_MIN_PERCENT}, {KARAOKE_FEATHER_MAX_PERCENT}]%，现值 {now}"
            ));
        }
        // 批次 8 解耦：两层不透明度是 0–100 的绝对百分比（不再是「相对主题 alpha
        // 的缩放系数」），越界夹回并记一笔。
        for (name, field) in [
            ("已唱层不透明度", &mut self.lyrics.karaoke.lit_opacity),
            ("未唱层不透明度", &mut self.lyrics.karaoke.rest_opacity),
        ] {
            if *field > 100 {
                *field = 100;
                fixes.push(format!("{name}越界，已夹到 100%，现值 100"));
            }
        }

        // 批次 4a：间距 / 微调越界一律夹回并记一笔。
        let spacing_before = self.lyrics.spacing;
        let _ = self.lyrics.spacing.clamp();
        if spacing_before.cover_spectrum_gap_epx != self.lyrics.spacing.cover_spectrum_gap_epx {
            fixes.push(format!(
                "封面与频谱间隙越界，已夹到 [{COVER_SPECTRUM_GAP_MIN_EPX}, {COVER_SPECTRUM_GAP_MAX_EPX}]，现值 {}",
                self.lyrics.spacing.cover_spectrum_gap_epx
            ));
        }
        if spacing_before.spectrum_lyrics_gap_epx != self.lyrics.spacing.spectrum_lyrics_gap_epx {
            fixes.push(format!(
                "频谱与歌词间隙越界，已夹到 [{SPECTRUM_LYRICS_GAP_MIN_EPX}, {SPECTRUM_LYRICS_GAP_MAX_EPX}]，现值 {}",
                self.lyrics.spacing.spectrum_lyrics_gap_epx
            ));
        }
        if spacing_before.lyric_box_width_epx != self.lyrics.spacing.lyric_box_width_epx {
            fixes.push(format!(
                "固定歌词框宽度越界，已夹到自动或 [{LYRIC_BOX_WIDTH_MIN_EPX}, {LYRIC_BOX_WIDTH_MAX_EPX}]，现值 {}",
                self.lyrics.spacing.lyric_box_width_epx
            ));
        }
        if spacing_before.next_line_offset_epx != self.lyrics.spacing.next_line_offset_epx {
            fixes.push(format!(
                "下一行错开量越界，已夹到 [{NEXT_LINE_OFFSET_MIN_EPX}, {NEXT_LINE_OFFSET_MAX_EPX}]，现值 {}",
                self.lyrics.spacing.next_line_offset_epx
            ));
        }
        if spacing_before.cover_margin_epx != self.lyrics.spacing.cover_margin_epx {
            fixes.push(format!(
                "封面留白越界，已夹到 [{COVER_MARGIN_MIN_EPX}, {COVER_MARGIN_MAX_EPX}]，现值 {}",
                self.lyrics.spacing.cover_margin_epx
            ));
        }
        if spacing_before.lyric_edge_fade_epx != self.lyrics.spacing.lyric_edge_fade_epx {
            fixes.push(format!(
                "歌词渐隐带长度越界，已夹到 [{LYRIC_EDGE_FADE_MIN_EPX}, {LYRIC_EDGE_FADE_MAX_EPX}]，现值 {}",
                self.lyrics.spacing.lyric_edge_fade_epx
            ));
        }

        // 歌词升级 v15：在线源白名单/去重、优先级去重、重试预算夹取、本地目录去空白去重。
        {
            let valid = [
                LYRICS_SOURCE_NETEASE,
                LYRICS_SOURCE_QQ,
                LYRICS_SOURCE_KUGOU,
                LYRICS_SOURCE_SODA,
            ];
            let mut seen: Vec<String> = Vec::new();
            let mut cleaned: Vec<String> = Vec::new();
            for id in &self.lyrics.sources.enabled {
                let id = id.trim().to_ascii_lowercase();
                if valid.contains(&id.as_str()) && !seen.contains(&id) {
                    seen.push(id.clone());
                    cleaned.push(id);
                }
            }
            if cleaned != self.lyrics.sources.enabled {
                self.lyrics.sources.enabled = cleaned;
                fixes.push("歌词在线源启用列表含未知/重复项，已规范化为合法来源 ID 并去重".into());
            }
            let mut seen: Vec<String> = Vec::new();
            let mut cleaned: Vec<String> = Vec::new();
            for id in &self.lyrics.sources.priority {
                let id = id.trim().to_ascii_lowercase();
                if valid.contains(&id.as_str()) && !seen.contains(&id) {
                    seen.push(id.clone());
                    cleaned.push(id);
                }
            }
            if cleaned != self.lyrics.sources.priority {
                self.lyrics.sources.priority = cleaned;
                fixes.push("歌词来源优先级含未知/重复项，已规范化为合法来源 ID 并去重".into());
            }
            if self.lyrics.retry_budget > 10 {
                self.lyrics.retry_budget = 10;
                fixes.push("歌词失败重试预算越界，已夹到上限 10 次".into());
            }
            let mut dirs: Vec<String> = Vec::new();
            for dir in &self.lyrics.local.directories {
                let dir = dir.trim().to_string();
                if !dir.is_empty() && !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
            if dirs != self.lyrics.local.directories {
                self.lyrics.local.directories = dirs;
                fixes.push("歌词本地目录列表含空项/重复项或首尾空白，已去除".into());
            }
        }

        // 批次 5：任务栏磨砂背景。非法风格回落中性；浓度 / 纹理透明度越界夹回，逐项记一笔。
        let background_before = self.background;
        let _ = self.background.clamp();
        if background_before.style != self.background.style {
            fixes.push("背景风格无效，已回落到中性".into());
        }
        if background_before.strength != self.background.strength {
            fixes.push(format!(
                "背景浓度越界，已夹到 [{BACKGROUND_STRENGTH_MIN_PERCENT}, {BACKGROUND_STRENGTH_MAX_PERCENT}]%，现值 {}",
                self.background.strength
            ));
        }
        if background_before.texture_opacity != self.background.texture_opacity {
            fixes.push(format!(
                "背景纹理透明度越界，已夹到 [{BACKGROUND_TEXTURE_OPACITY_MIN_PERCENT}, {BACKGROUND_TEXTURE_OPACITY_MAX_PERCENT}]%，现值 {}",
                self.background.texture_opacity
            ));
        }

        fixes
    }

    /// 歌词下一行字号（Epx，96dpi 基准）：恒为当前行减 [`LYRIC_NEXT_DELTA_EPX`]。
    ///
    /// **不在配置里单独存**：用户裁决只调一个字号，两行差固定 3 Epx，避免出现
    /// 「下一行比当前行还大」这种能把自己玩坏的组合。
    pub fn lyric_next_epx(&self) -> u8 {
        self.lyric_cur_epx.saturating_sub(LYRIC_NEXT_DELTA_EPX)
    }

    /// 目标显示器（`None` = 没有偏好）。
    pub fn target_device_or_none(&self) -> Option<&str> {
        let s = self.target_device.trim();
        (!s.is_empty()).then_some(s)
    }

    /// 拷一份并改版本号（单测里对比「除版本外都等于默认值」用）。
    pub fn with_version(&self, version: u32) -> Self {
        let mut c = self.clone();
        c.version = version;
        c
    }

    /// 是否允许联网检索歌词（AC-NF7.4）。
    ///
    /// 两个条件同时成立才允许：歌词功能开着 **且** 不是完全离线模式。
    pub fn allows_network(&self) -> bool {
        self.lyrics.enabled && !self.lyrics.offline
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v15_defaults_and_v14_migration_keep_new_lyrics_settings() {
        let c = Config::default();
        assert_eq!(c.lyrics.sources.enabled, vec!["netease".to_string(), "qq".to_string()]);
        assert!(c.lyrics.sources.priority.is_empty());
        assert_eq!(c.lyrics.sources.online_rule, LyricsOnlineRule::Default);
        assert!(c.lyrics.sources.prefer_word_by_word);
        assert!(c.lyrics.local.directories.is_empty());
        assert_eq!(c.lyrics.local.mode, LyricsLocalMode::FallbackOnly);
        assert!(c.lyrics.bilingual.keep_translation_with_romanization);
        assert_eq!(c.lyrics.retry_budget, 0);
        assert!(c.lyrics.pipeline_v2);
        let mut old: Config = toml::from_str("version = 14\ntheme = \"dark\"\n[lyrics]\nenabled = true\n").unwrap();
        let m = old.migrate();
        assert!(matches!(m, Migration::Upgraded { from: 14, .. }), "{m:?}");
        assert_eq!(old.version, CONFIG_VERSION);
        assert_eq!(
            old.lyrics.sources.enabled,
            vec!["netease".to_string(), "qq".to_string()]
        );
        assert!(old.lyrics.pipeline_v2);
        assert!(old.lyrics.bilingual.keep_translation_with_romanization);
        assert_eq!(old.lyrics.local.mode, LyricsLocalMode::FallbackOnly);
        // 非法来源/优先级/重试预算/目录在 validate 中被规范化并记录原因。
        let mut dirty = Config::default();
        dirty.lyrics.sources.enabled = vec!["netease".into(), "lrclib".into(), "netease".into(), "kugou".into()];
        dirty.lyrics.sources.priority = vec!["soda".into(), "unknown".into(), "soda".into()];
        dirty.lyrics.retry_budget = 99;
        dirty.lyrics.local.directories = vec![" C:\\Lyrics ".into(), "".into(), "C:\\Lyrics".into()];
        // 注意：validate 只做白名单/去重/夹取，不判断目录是否存在。
        let dirty_dirs = dirty.lyrics.local.directories.clone();
        let fixes = dirty.validate();
        assert!(!fixes.is_empty());
        assert_eq!(
            dirty.lyrics.sources.enabled,
            vec!["netease".to_string(), "kugou".to_string()]
        );
        assert_eq!(dirty.lyrics.sources.priority, vec!["soda".to_string()]);
        assert_eq!(dirty.lyrics.retry_budget, 10);
        assert_eq!(dirty.lyrics.local.directories, vec!["C:\\Lyrics".to_string()]);
        assert_ne!(dirty_dirs, dirty.lyrics.local.directories);
    }
    #[test]
    fn default_is_documented_shape() {
        let c = Config::default();
        assert_eq!(c.version, CONFIG_VERSION);
        assert!(c.visible);
        assert_eq!(c.target_device, "");
        assert_eq!(c.theme, ThemeMode::Auto);
        // 批次 5 任务栏磨砂背景默认值：材质透明 = 不改变既有观感。
        assert_eq!(c.background.material, BackgroundMaterial::Transparent);
        assert!(!c.background.keep_when_idle, "空闲时默认不常驻背景");
        assert!(c.background.base_layer, "底色层默认开");
        assert!(c.background.cover_texture, "封面模糊纹理层默认开");
        assert_eq!(
            c.background.texture_opacity, BACKGROUND_TEXTURE_OPACITY_DEFAULT_PERCENT,
            "纹理透明度默认 42%"
        );
        assert_eq!(
            c.background.strength, BACKGROUND_STRENGTH_DEFAULT_PERCENT,
            "背景浓度默认 32%"
        );
        assert_eq!(c.background.style, BackgroundStyle::Neutral, "背景风格默认中性");
        assert!(!c.background.coexist_hint_shown, "共存提示默认未显示");
        assert!(c.spectrum.enabled);
        assert_eq!(c.spectrum.band_count, BAND_COUNT_DEFAULT);
        assert!(c.lyrics.enabled, "歌词默认必须开着，否则用户第一眼看不到歌词");
        assert!(!c.lyrics.offline, "完全离线模式默认关闭");
        assert_eq!(c.lyrics.conversion, ConversionMode::None);
        assert!(c.lyrics.text.filter_credits, "署名过滤默认开");
        assert!(c.lyrics.text.filter_placeholders, "占位文本过滤默认开");
        assert!(c.lyrics.text.hide_kana_annotations, "假名注音隐藏默认开（既有行为）");
        assert!(
            !c.lyrics.text.hide_bracket_annotations,
            "括号标注隐藏默认关闭（既有观感）"
        );
        assert!(c.diagnostics.enabled);
        assert!(c.diagnostics.to_log);
        // A-6 外观可调项（v3）
        assert_eq!(c.lyric_cur_epx, LYRIC_CUR_EPX_DEFAULT, "歌词字号默认是 P1-3 定稿值");
        assert!(c.avoid_icons, "图标避让默认开着（v0.4 行为）");
        // 批次 2 频谱默认值：保持既有面积 / 100% / 100% / 20Hz / 相对增益关 / 前景取色 / 当前设备。
        assert_eq!(c.spectrum.style, SpectrumStyle::Area);
        assert_eq!(c.spectrum.height_percent, SPECTRUM_HEIGHT_DEFAULT_PERCENT);
        assert_eq!(c.spectrum.sensitivity_percent, SPECTRUM_SENSITIVITY_DEFAULT_PERCENT);
        assert_eq!(c.spectrum.sample_hz, SPECTRUM_SAMPLE_HZ_DEFAULT);
        assert!(!c.spectrum.relative_gain);
        assert_eq!(c.spectrum.color_source, SpectrumColorSource::Foreground);
        assert_eq!(c.spectrum.capture_source, SpectrumCaptureSource::CurrentDevice);
    }

    /// A-6：v2 旧配置（没有四个新字段）迁移到 v3 后，必须拿到默认值而不是 0。
    ///
    /// 这条钉的是「容器级 `#[serde(default)]` 走 `Config::default()`」这个前提：
    /// 如果哪天有人给字段加了 `#[serde(default)]` 字段级属性、或者把 `Default` 改成
    /// 全零，旧用户会突然看到 0 号字 / 0 秒转速 —— 那是比「设置没生效」更糟的回归。
    #[test]
    fn v2_config_gains_default_appearance_settings() {
        let mut c = Config::default().with_version(2);
        // 模拟旧文件里只有 v2 的字段：把四个新字段清成 0/false，验证迁移会补默认值。
        c.lyric_cur_epx = 0;
        c.avoid_icons = false;
        let m = c.migrate();

        assert!(matches!(m, Migration::Upgraded { from: 2, .. }), "应记 v2→v3：{m:?}");
        assert_eq!(c.version, CONFIG_VERSION);
        // 迁移**不负责**补字段值（serde 已经补过）；它只负责版本号与日志。
        // 所以这里断言的是「迁移不会把默认值写坏」，配合上面的 Default 断言一起看。
        assert_eq!(c.lyric_cur_epx, 0, "migrate 不改字段值，补值靠 serde(default)");

        // 真正的「旧文件 → 默认值」链路用空 TOML 验（等价于旧文件缺字段）。
        let parsed: Config = toml::from_str("").expect("空配置必须能解析");
        assert_eq!(parsed.lyric_cur_epx, LYRIC_CUR_EPX_DEFAULT);
        assert!(parsed.avoid_icons);
    }

    /// A-6：四个可调项越界时必须夹回并返回文字，不许静默。
    #[test]
    fn out_of_range_appearance_settings_are_clamped() {
        let mut c = Config {
            lyric_cur_epx: 0,
            ..Default::default()
        };

        let fixes = c.validate();

        assert_eq!(c.lyric_cur_epx, LYRIC_CUR_EPX_MIN);
        assert_eq!(fixes.len(), 1, "越界要有说明：{fixes:?}");
        assert!(fixes[0].contains("歌词字号"), "{fixes:?}");
    }

    /// A-6 / v1.11.1：下一行字号恒为当前行 − 3，且不会下溢。
    #[test]
    fn lyric_next_epx_is_three_below_current() {
        let mut c = Config::default();
        assert_eq!(LYRIC_NEXT_DELTA_EPX, 3);
        assert_eq!(c.lyric_next_epx(), LYRIC_CUR_EPX_DEFAULT - LYRIC_NEXT_DELTA_EPX);
        c.lyric_cur_epx = LYRIC_CUR_EPX_MAX;
        assert_eq!(c.lyric_next_epx(), LYRIC_CUR_EPX_MAX - LYRIC_NEXT_DELTA_EPX);
        // 配置被手改成 0 / 1 时（validate 之前）也不能 panic。
        c.lyric_cur_epx = 0;
        assert_eq!(c.lyric_next_epx(), 0);
    }

    #[test]
    fn empty_toml_parses_to_defaults() {
        // 空文件 / 全缺字段都必须能读成默认值（serde(default) 的意义）。
        let c: Config = toml::from_str("").expect("空配置必须能解析");
        let d = Config::default();
        // 唯一的差别是 version：没写就是 v0（见 `Config::version` 的说明）。
        assert_eq!(c.version, 0);
        assert_eq!(c.with_version(CONFIG_VERSION), d);
    }

    #[test]
    fn partial_toml_keeps_other_defaults() {
        let c: Config = toml::from_str("spectrum = { band_count = 20 }").unwrap();
        assert_eq!(c.spectrum.band_count, 20);
        assert!(c.spectrum.enabled, "只写了 band_count，enabled 必须保持默认 true");
        assert!(c.lyrics.enabled);
    }

    /// v1→v2：`orientation` 档位已删除，旧文件里的该字段必须被**安全忽略**
    /// 而不是让整个配置读失败（否则用户升级后配置会「坏掉」）。
    #[test]
    fn legacy_orientation_key_is_ignored_on_upgrade() {
        let c: Config =
            toml::from_str("version = 1\norientation = \"force-horizontal\"").expect("旧字段不能让配置读失败");
        assert_eq!(c.version, 1);
        let mut c = c;
        let m = c.migrate();
        assert!(matches!(m, Migration::Upgraded { from: 1, .. }), "v1 必须被迁移：{m:?}");
        assert_eq!(c.version, CONFIG_VERSION);
        let steps = match m {
            Migration::Upgraded { steps, .. } => steps,
            other => panic!("期望 Upgraded，得到 {other:?}"),
        };
        assert!(
            steps.iter().any(|s| s.contains("orientation")),
            "迁移日志必须提到 orientation 被删除，实际 {steps:?}"
        );
        // 迁移后写盘不再带这个字段。
        let out = toml::to_string(&c).unwrap();
        assert!(
            !out.contains("orientation"),
            "迁移后写出的配置不得再有 orientation：\n{out}"
        );
    }

    /// 删除字段后，越界值校验不能再检查它（否则会引用不存在的字段）。
    #[test]
    fn validate_no_longer_mentions_orientation() {
        let mut c = Config::default();
        let fixes = c.validate();
        assert!(
            !fixes.iter().any(|f| f.contains("direction") || f.contains("方向")),
            "validate 不该再报方向相关修正：{fixes:?}"
        );
    }

    #[test]
    fn theme_and_conversion_round_trip() {
        for m in ThemeMode::ALL {
            let c: Config = toml::from_str(&format!("theme = \"{}\"", m.as_str())).unwrap();
            assert_eq!(c.theme, m);
            assert_eq!(ThemeMode::parse(m.as_str()), Some(m));
        }
        for m in ConversionMode::ALL {
            let c: Config = toml::from_str(&format!("[lyrics]\nconversion = \"{}\"", m.as_str())).unwrap();
            assert_eq!(c.lyrics.conversion, m);
            assert_eq!(ConversionMode::parse(m.as_str()), Some(m));
        }
    }

    #[test]
    fn band_count_is_clamped_and_reported() {
        let mut c = Config::default();
        c.spectrum.band_count = 0;
        let fixes = c.validate();
        assert_eq!(c.spectrum.band_count, BAND_COUNT_MIN);
        assert_eq!(fixes.len(), 1, "夹取必须报一条：{fixes:?}");
        assert!(fixes[0].contains("频谱柱数越界"));

        let mut c = Config::default();
        c.spectrum.band_count = 200;
        let fixes = c.validate();
        assert_eq!(c.spectrum.band_count, BAND_COUNT_MAX);
        assert_eq!(fixes.len(), 1);

        // 合法值不产生噪音。
        let mut c = Config::default();
        c.spectrum.band_count = 20;
        assert!(c.validate().is_empty());
    }

    #[test]
    fn spectrum_style_and_source_round_trip() {
        for s in SpectrumStyle::ALL {
            let c: Config = toml::from_str(&format!("[spectrum]\nstyle = \"{}\"", s.as_str())).unwrap();
            assert_eq!(c.spectrum.style, s);
            assert_eq!(SpectrumStyle::parse(s.as_str()), Some(s));
            assert!(!s.label().is_empty());
        }
        for s in SpectrumColorSource::ALL {
            let c: Config = toml::from_str(&format!("[spectrum]\ncolor_source = \"{}\"", s.as_str())).unwrap();
            assert_eq!(c.spectrum.color_source, s);
            assert_eq!(SpectrumColorSource::parse(s.as_str()), Some(s));
            assert!(!s.label().is_empty());
        }
        for s in SpectrumCaptureSource::ALL {
            let c: Config = toml::from_str(&format!("[spectrum]\ncapture_source = \"{}\"", s.as_str())).unwrap();
            assert_eq!(c.spectrum.capture_source, s);
            assert_eq!(SpectrumCaptureSource::parse(s.as_str()), Some(s));
            assert!(!s.label().is_empty());
        }
        assert_eq!(SpectrumStyle::parse("unknown"), None);
        assert_eq!(SpectrumColorSource::parse("unknown"), None);
        assert_eq!(SpectrumCaptureSource::parse("unknown"), None);
    }

    #[test]
    fn partial_spectrum_keeps_styles_defaults() {
        let c: Config = toml::from_str("spectrum = { sample_hz = 8 }").unwrap();
        assert_eq!(c.spectrum.sample_hz, 8);
        assert_eq!(c.spectrum.style, SpectrumStyle::Area);
        assert_eq!(c.spectrum.height_percent, 100);
        assert_eq!(c.spectrum.sensitivity_percent, 100);
        assert!(!c.spectrum.relative_gain);
        assert_eq!(c.spectrum.color_source, SpectrumColorSource::Foreground);
        assert_eq!(c.spectrum.capture_source, SpectrumCaptureSource::CurrentDevice);
    }

    #[test]
    fn batch2_spectrum_values_are_clamped_and_reported() {
        let mut c = Config::default();
        c.spectrum.height_percent = 0;
        c.spectrum.sensitivity_percent = 255;
        c.spectrum.sample_hz = 1;
        let fixes = c.validate();
        assert_eq!(c.spectrum.height_percent, SPECTRUM_HEIGHT_MIN_PERCENT);
        assert_eq!(c.spectrum.sensitivity_percent, SPECTRUM_SENSITIVITY_MAX_PERCENT);
        assert_eq!(c.spectrum.sample_hz, SPECTRUM_SAMPLE_HZ_MIN);
        assert_eq!(fixes.len(), 3, "{fixes:?}");
        assert!(fixes.iter().any(|f| f.contains("高度")));
        assert!(fixes.iter().any(|f| f.contains("灵敏度")));
        assert!(fixes.iter().any(|f| f.contains("采样频率")));

        c.spectrum.height_percent = 101;
        c.spectrum.sensitivity_percent = 9;
        c.spectrum.sample_hz = 31;
        let _ = c.validate();
        assert_eq!(c.spectrum.height_percent, SPECTRUM_HEIGHT_MAX_PERCENT);
        assert_eq!(c.spectrum.sensitivity_percent, SPECTRUM_SENSITIVITY_MIN_PERCENT);
        assert_eq!(c.spectrum.sample_hz, SPECTRUM_SAMPLE_HZ_MAX);
        // 三个枚举本身没有越界表示；合法值不报噪音。
        c.spectrum.style = SpectrumStyle::Dots;
        c.spectrum.color_source = SpectrumColorSource::Cover;
        c.spectrum.capture_source = SpectrumCaptureSource::CurrentMedia;
        assert!(c.validate().is_empty());

        // v2.5.0：灵敏度常量钉死为 10 / 100 / 150；150 被接受、151 夹到 150。
        assert_eq!(SPECTRUM_SENSITIVITY_MIN_PERCENT, 10);
        assert_eq!(SPECTRUM_SENSITIVITY_DEFAULT_PERCENT, 100);
        assert_eq!(SPECTRUM_SENSITIVITY_MAX_PERCENT, 150);
        let mut c = Config::default();
        c.spectrum.sensitivity_percent = 150;
        assert!(c.validate().is_empty(), "{:?}", c.validate());
        assert_eq!(c.spectrum.sensitivity_percent, 150);
        c.spectrum.sensitivity_percent = 151;
        let fixes = c.validate();
        assert_eq!(c.spectrum.sensitivity_percent, 150, "151 必须夹到上限 150");
        assert_eq!(fixes.len(), 1, "{fixes:?}");
        assert!(fixes[0].contains("灵敏度"), "{fixes:?}");
    }

    #[test]
    fn v4_config_upgrades_with_batch2_defaults() {
        // v4 文件只写旧频谱字段；新字段必须由 serde 补默认，迁移记一笔。
        let mut c: Config = toml::from_str("version = 4\n[spectrum]\nenabled = true\nband_count = 20\n").unwrap();
        assert_eq!(c.spectrum.style, SpectrumStyle::Area);
        assert_eq!(c.spectrum.sample_hz, SPECTRUM_SAMPLE_HZ_DEFAULT);
        let m = c.migrate();
        assert!(matches!(m, Migration::Upgraded { from: 4, .. }), "{m:?}");
        assert_eq!(c.version, CONFIG_VERSION);
        let steps = match m {
            Migration::Upgraded { steps, .. } => steps,
            _ => Vec::new(),
        };
        assert!(steps.iter().any(|s| s.contains("v4→v5")), "{steps:?}");
        assert_eq!(c.spectrum.band_count, 20, "旧值不能被迁移覆盖");
    }

    /// 批次 3：v5 旧配置升级后补齐擦亮/居中字段，且默认保持旧观感。
    #[test]
    fn v5_config_upgrades_with_batch3_defaults() {
        let mut c: Config = toml::from_str("version = 5\n[lyrics]\nenabled = true\n").unwrap();
        assert!(c.lyrics.karaoke.enabled);
        assert_eq!(c.lyrics.karaoke.feather_percent, KARAOKE_FEATHER_DEFAULT_PERCENT);
        assert_eq!(c.lyrics.karaoke.lit_color, LyricColorPreset::White);
        assert_eq!(c.lyrics.karaoke.rest_color, LyricColorPreset::White);
        assert_eq!(c.lyrics.karaoke.lit_opacity, 100);
        assert_eq!(c.lyrics.karaoke.rest_opacity, 80);
        assert_eq!(c.lyrics.layout.alignment, LyricAlignment::Left);
        assert!(!c.lyrics.layout.center_last_only);
        assert!(c.lyrics.layout.animate_centering);
        let m = c.migrate();
        assert!(matches!(m, Migration::Upgraded { from: 5, .. }), "{m:?}");
        let steps = match m {
            Migration::Upgraded { steps, .. } => steps,
            _ => Vec::new(),
        };
        assert!(steps.iter().any(|s| s.contains("v5→v6")), "{steps:?}");
        assert_eq!(c.version, CONFIG_VERSION);
    }

    #[test]
    fn batch3_settings_clamp_and_report() {
        let mut c = Config::default();
        c.lyrics.karaoke.feather_percent = 99;
        c.lyrics.karaoke.lit_opacity = 200;
        c.lyrics.karaoke.rest_opacity = 101;
        let fixes = c.validate();
        assert_eq!(c.lyrics.karaoke.feather_percent, KARAOKE_FEATHER_MAX_PERCENT);
        assert_eq!(c.lyrics.karaoke.lit_opacity, 100);
        assert_eq!(c.lyrics.karaoke.rest_opacity, 100);
        assert_eq!(fixes.len(), 3, "{fixes:?}");
        assert!(fixes[0].contains("过渡带"));
        assert!(fixes[1].contains("已唱层"));
        assert!(fixes[2].contains("未唱层"));
        // 合法边界值不产生噪音。
        c.lyrics.karaoke.feather_percent = 0;
        c.lyrics.karaoke.lit_opacity = 0;
        c.lyrics.karaoke.rest_opacity = 100;
        assert!(c.validate().is_empty());
    }

    #[test]
    fn batch3_enums_round_trip_and_parse() {
        for a in LyricAlignment::ALL {
            assert_eq!(LyricAlignment::parse(a.as_str()), Some(a));
            assert!(!a.label().is_empty());
        }
        assert_eq!(LyricColorPreset::ALL.len(), 12, "原有 6 色 + 新增 6 色");
        for p in LyricColorPreset::ALL {
            assert_eq!(LyricColorPreset::parse(p.as_str()), Some(p));
            assert!(!p.label().is_empty());
        }
        assert_eq!(LyricColorPreset::White.rgb(), [255, 255, 255]);
        // 批次 8 解耦：旧文件里的 `lit_color = "theme"` 由 serde alias 归并为白色。
        let old: Config = toml::from_str("version = 11\n[lyrics.karaoke]\nlit_color = \"theme\"\n").unwrap();
        assert_eq!(old.lyrics.karaoke.lit_color, LyricColorPreset::White);
    }

    #[test]
    fn lyric_color_presets_all_twelve_have_documented_values_and_round_trip() {
        use LyricColorPreset::*;
        let expected = [
            (White, "white", "白色", [0xFF, 0xFF, 0xFF]),
            (WarmGold, "warm-gold", "暖金", [0xFF, 0xD1, 0x66]),
            (SkyBlue, "sky-blue", "天蓝", [0x7C, 0xC4, 0xFF]),
            (Rose, "rose", "樱粉", [0xFF, 0x9B, 0xB3]),
            (Mint, "mint", "薄荷", [0x7C, 0xE0, 0xC0]),
            (Black, "black", "黑色", [0x1C, 0x1C, 0x1C]),
            (WarmOrange, "warm-orange", "暖橙", [0xFF, 0xB0, 0x66]),
            (Coral, "coral", "珊瑚", [0xFF, 0x8F, 0x8F]),
            (Lavender, "lavender", "薰衣草", [0xC7, 0xA6, 0xFF]),
            (Lime, "lime", "青柠", [0xB7, 0xE9, 0x8A]),
            (Cream, "cream", "米白", [0xFF, 0xF0, 0xD2]),
            (MistBlue, "mist-blue", "雾蓝", [0xA9, 0xC4, 0xF5]),
        ];
        assert_eq!(LyricColorPreset::ALL.len(), expected.len());
        for (idx, (preset, name, label, rgb)) in expected.into_iter().enumerate() {
            assert_eq!(LyricColorPreset::ALL[idx], preset, "第 {idx} 项顺序不能变");
            assert_eq!(preset.as_str(), name);
            assert_eq!(preset.label(), label);
            assert_eq!(preset.rgb(), rgb);
            assert_eq!(LyricColorPreset::parse(name), Some(preset));
            let mut c = Config::default();
            c.lyrics.karaoke.lit_color = preset;
            c.lyrics.karaoke.rest_color = preset;
            let s = toml::to_string_pretty(&c).unwrap();
            assert!(s.contains(&format!("lit_color = \"{name}\"")), "{s}");
            let back: Config = toml::from_str(&s).unwrap();
            assert_eq!(back.lyrics.karaoke.lit_color, preset);
            assert_eq!(back.lyrics.karaoke.rest_color, preset);
        }
        assert_eq!(LyricColorPreset::parse("unknown"), None);
    }

    // ---- 批次 8：歌词页颜色与主题解耦 ----

    #[test]
    fn batch8_theme_decouple_migration_and_defaults() {
        // v11 旧文件：`lit_color = "theme"` 归并白色；缺省的两层不透明度由 Default
        // 补成 100 / 80（恰好等于旧「跟随主题」观感）；迁移只记一笔日志。
        let mut c: Config = toml::from_str("version = 11\n[lyrics.karaoke]\nlit_color = \"theme\"\n").unwrap();
        assert_eq!(c.lyrics.karaoke.lit_color, LyricColorPreset::White);
        assert_eq!(c.lyrics.karaoke.rest_color, LyricColorPreset::White);
        assert_eq!(c.lyrics.karaoke.lit_opacity, 100);
        assert_eq!(c.lyrics.karaoke.rest_opacity, 80);
        let m = c.migrate();
        assert!(matches!(m, Migration::Upgraded { from: 11, .. }), "{m:?}");
        let steps = match m {
            Migration::Upgraded { steps, .. } => steps,
            _ => Vec::new(),
        };
        assert!(steps.iter().any(|s| s.contains("v11→v12")), "{steps:?}");
        assert!(steps.iter().any(|s| s.contains("解耦")), "{steps:?}");
        assert_eq!(c.version, CONFIG_VERSION);

        // 旧文件里显式写过的不透明度原值保留（不再相对主题 alpha 缩放）。
        let mut kept: Config = toml::from_str(
            "version = 11\n[lyrics.karaoke]\nlit_color = \"warm-gold\"\nrest_color = \"black\"\nlit_opacity = 60\nrest_opacity = 50\n",
        )
        .unwrap();
        assert_eq!(kept.lyrics.karaoke.lit_color, LyricColorPreset::WarmGold);
        assert_eq!(kept.lyrics.karaoke.rest_color, LyricColorPreset::Black);
        assert_eq!(kept.lyrics.karaoke.lit_opacity, 60);
        assert_eq!(kept.lyrics.karaoke.rest_opacity, 50);
        let _ = kept.migrate();

        // 新默认值能往返（u8 不透明度 / 具名色直接序列化为数字与字符串）。
        let fresh = Config::default();
        let s = toml::to_string_pretty(&fresh).unwrap();
        let back: Config = toml::from_str(&s).unwrap();
        assert_eq!(back, fresh, "批次 8 新默认值必须能往返");
        assert!(!s.contains("\"theme\""), "新配置文件里不应再出现跟随主题档：{s}");
    }

    #[test]
    fn target_device_whitespace_is_trimmed() {
        let mut c = Config {
            target_device: "  \\\\?\\DISPLAY#X  ".into(),
            ..Config::default()
        };
        let fixes = c.validate();
        assert_eq!(c.target_device, "\\\\?\\DISPLAY#X");
        assert_eq!(fixes.len(), 1);
        assert_eq!(c.target_device_or_none(), Some("\\\\?\\DISPLAY#X"));
    }

    #[test]
    fn empty_target_device_means_no_preference() {
        // AC-MD2.4 的运行时前提：没有偏好时不能把空串当 DeviceID 去匹配。
        let mut c = Config::default();
        assert_eq!(c.target_device_or_none(), None);
        c.target_device = "   ".into();
        c.validate();
        assert_eq!(c.target_device_or_none(), None);
    }

    #[test]
    fn migration_from_v0_fills_defaults() {
        let mut c: Config = toml::from_str("visible = false").unwrap();
        assert_eq!(c.version, 0, "没写 version 的文件按 v0 读");
        let m = c.migrate();
        assert_eq!(c.version, CONFIG_VERSION);
        assert!(m.needs_rewrite());
        match m {
            Migration::Upgraded { from, steps } => {
                assert_eq!(from, 0);
                assert!(!steps.is_empty());
                assert!(steps[0].contains("v0→v1"));
            }
            other => panic!("应升级，实得 {other:?}"),
        }
        assert!(!c.visible, "用户显式写的值不能被迁移改掉");
    }

    #[test]
    fn migration_of_current_version_is_noop() {
        let mut c = Config::default();
        assert_eq!(c.migrate(), Migration::UpToDate);
        assert!(!c.migrate().needs_rewrite());
    }

    #[test]
    fn newer_config_is_left_alone() {
        // 用户降级程序时，新版本的配置文件不能被旧程序覆盖。
        let mut c = Config {
            version: CONFIG_VERSION + 7,
            ..Config::default()
        };
        let m = c.migrate();
        assert_eq!(
            m,
            Migration::Newer {
                from: CONFIG_VERSION + 7
            }
        );
        assert!(!m.needs_rewrite(), "更新版本的文件绝不能重写");
        assert!(m.summary().contains("比程序支持的"));
        assert_eq!(c.version, CONFIG_VERSION + 7, "版本号也不能被改");
    }

    #[test]
    fn allows_network_requires_both_switches() {
        // AC-NF7.4：离线模式下对外连接必须恒为 0。
        let mut c = Config::default();
        assert!(c.allows_network());

        c.lyrics.offline = true;
        assert!(!c.allows_network(), "完全离线模式必须关掉联网");

        c.lyrics.offline = false;
        c.lyrics.enabled = false;
        assert!(!c.allows_network(), "歌词关了也不该联网");
    }

    #[test]
    fn serialized_form_is_human_editable() {
        // 用户要能手改（§1.3「人可读、可 diff、可手改」）：必须是带节名的 TOML，
        // 而不是一行 JSON 或者被压平的点号键。
        let s = toml::to_string_pretty(&Config::default()).unwrap();
        assert!(s.contains("[spectrum]"), "缺少 [spectrum] 节：\n{s}");
        assert!(s.contains("band_count = 14"), "缺少 band_count：\n{s}");
        assert!(s.contains("[lyrics]"));
        assert!(s.contains("offline = false"));
        assert!(s.contains("[background]"), "缺少 [background] 节：\n{s}");
        assert!(s.contains("style = \"neutral\""), "背景风格应写规范字符串：\n{s}");
        assert!(s.contains("strength = 32"), "背景浓度应写默认值：\n{s}");
        // 往返必须完全一致（写盘→读回不丢信息）。
        let back: Config = toml::from_str(&s).unwrap();
        assert_eq!(back, Config::default());
    }

    // ---- 批次 4a：组件间距 ----

    #[test]
    fn batch4_spacing_presets_scale_gaps_and_internal_spacing() {
        // 三档必须按「紧凑 < 均衡 < 信息丰富」单调，且均衡档是旧观感基线。
        assert_eq!(LyricSpacingPreset::default(), LyricSpacingPreset::Balanced);
        assert!(LyricSpacingPreset::Compact.gap_delta_epx() < LyricSpacingPreset::Balanced.gap_delta_epx());
        assert!(LyricSpacingPreset::Balanced.gap_delta_epx() < LyricSpacingPreset::Rich.gap_delta_epx());
        assert_eq!(LyricSpacingPreset::Balanced.gap_delta_epx(), 0, "均衡档不能改旧几何");
        assert!(
            LyricSpacingPreset::Compact.internal_scale_percent()
                < LyricSpacingPreset::Balanced.internal_scale_percent()
        );
        assert!(
            LyricSpacingPreset::Balanced.internal_scale_percent() < LyricSpacingPreset::Rich.internal_scale_percent()
        );
        for p in LyricSpacingPreset::ALL {
            assert_eq!(LyricSpacingPreset::parse(p.as_str()), Some(p));
            assert!(!p.label().is_empty());
        }

        // 组件间隙 = 微调值 + 档位偏移（夹在安全范围）。
        let mut s = LyricsSpacingConfig {
            cover_spectrum_gap_epx: 3,
            spectrum_lyrics_gap_epx: 0,
            ..LyricsSpacingConfig::default()
        };
        s.preset = LyricSpacingPreset::Compact;
        assert_eq!(s.effective_cover_spectrum_gap_epx(), 2);
        assert_eq!(s.effective_spectrum_lyrics_gap_epx(), 0, "紧凑档的负偏移不能变成下溢");
        s.preset = LyricSpacingPreset::Balanced;
        assert_eq!(s.effective_cover_spectrum_gap_epx(), 3);
        assert_eq!(s.effective_spectrum_lyrics_gap_epx(), 0);
        s.preset = LyricSpacingPreset::Rich;
        assert_eq!(s.effective_cover_spectrum_gap_epx(), 5);
        assert_eq!(s.effective_spectrum_lyrics_gap_epx(), 2);

        // 内部间距：主字距随字号线性缩放；均衡档在默认 19px 字号下仍是旧值 2px。
        let balanced = LyricsSpacingConfig::default();
        assert_eq!(balanced.main_gap_px(19.0), 2, "均衡档必须保持旧主字距");
        assert_eq!(balanced.column_gap_px(96), 4, "均衡档必须保持旧列间距");
        let compact = LyricsSpacingConfig {
            preset: LyricSpacingPreset::Compact,
            ..balanced
        };
        let rich = LyricsSpacingConfig {
            preset: LyricSpacingPreset::Rich,
            ..balanced
        };
        // 字号越大间距越大：40px 字号下三档严格递增。
        let c40 = compact.main_gap_px(40.0);
        let b40 = balanced.main_gap_px(40.0);
        let r40 = rich.main_gap_px(40.0);
        assert!(c40 < b40 && b40 < r40, "主字距应随档位递增：{c40} < {b40} < {r40}");
        assert_eq!(c40, 3);
        assert_eq!(b40, 4);
        assert_eq!(r40, 6);
        // 字号跟着比例走：80px 是 40px 的两倍左右。
        assert!(balanced.main_gap_px(80.0) > b40);
        // 竖排列间距同档位缩放。
        assert!(compact.column_gap_px(96) < balanced.column_gap_px(96));
        assert!(balanced.column_gap_px(96) < rich.column_gap_px(96));
        assert_eq!(compact.column_gap_px(96), 3);
        assert_eq!(rich.column_gap_px(96), 6);
        // 异常字号不能除零或产生负间距：至少 1px。
        for bad in [0.0, -12.0, f32::NAN, f32::INFINITY] {
            assert_eq!(balanced.main_gap_px(bad), 1, "字号 {bad} 时应保底 1px");
        }

        // 其余微调项按 DPI 换算。
        assert_eq!(balanced.next_line_offset_px(96), 2);
        assert_eq!(balanced.edge_fade_px(96), 24);
        assert_eq!(balanced.cover_margin_px(96), 2);
        assert_eq!(balanced.edge_fade_px(144), 36);
        assert_eq!(balanced.cover_margin_px(144), 3);
    }

    #[test]
    fn batch4_spacing_out_of_range_values_are_clamped_and_reported() {
        let mut c = Config::default();
        c.lyrics.spacing.cover_spectrum_gap_epx = 200;
        c.lyrics.spacing.spectrum_lyrics_gap_epx = 200;
        c.lyrics.spacing.lyric_box_width_epx = 50;
        c.lyrics.spacing.next_line_offset_epx = 99;
        c.lyrics.spacing.cover_margin_epx = 99;
        c.lyrics.spacing.lyric_edge_fade_epx = 200;
        let fixes = c.validate();
        assert_eq!(c.lyrics.spacing.cover_spectrum_gap_epx, COVER_SPECTRUM_GAP_MAX_EPX);
        assert_eq!(c.lyrics.spacing.spectrum_lyrics_gap_epx, SPECTRUM_LYRICS_GAP_MAX_EPX);
        assert_eq!(c.lyrics.spacing.lyric_box_width_epx, LYRIC_BOX_WIDTH_MIN_EPX);
        assert_eq!(c.lyrics.spacing.next_line_offset_epx, NEXT_LINE_OFFSET_MAX_EPX);
        assert_eq!(c.lyrics.spacing.cover_margin_epx, COVER_MARGIN_MAX_EPX);
        assert_eq!(c.lyrics.spacing.lyric_edge_fade_epx, LYRIC_EDGE_FADE_MAX_EPX);
        assert_eq!(fixes.len(), 6, "六项越界都应逐项报告：{fixes:?}");
        for kw in [
            "封面与频谱间隙",
            "频谱与歌词间隙",
            "固定歌词框宽度",
            "下一行错开量",
            "封面留白",
            "歌词渐隐带",
        ] {
            assert!(
                fixes.iter().any(|f| f.contains(kw)),
                "缺少「{kw}」的修正说明：{fixes:?}"
            );
        }
        // 夹过之后再次校验必须安静（不能每次启动都报同一条）。
        assert!(c.validate().is_empty());

        // 上界越界。
        c.lyrics.spacing.lyric_box_width_epx = 9999;
        c.validate();
        assert_eq!(c.lyrics.spacing.lyric_box_width_epx, LYRIC_BOX_WIDTH_MAX_EPX);

        // 自动宽度 0 是合法值，不能被夹成 96。
        let mut auto = LyricsSpacingConfig {
            lyric_box_width_epx: 0,
            ..Default::default()
        };
        assert!(!auto.clamp());
        assert_eq!(auto.lyric_box_width_epx, 0);
        // 边界值合法且不报。
        c.lyrics.spacing = LyricsSpacingConfig {
            preset: LyricSpacingPreset::Balanced,
            cover_spectrum_gap_epx: COVER_SPECTRUM_GAP_MIN_EPX,
            spectrum_lyrics_gap_epx: SPECTRUM_LYRICS_GAP_MAX_EPX,
            lyric_box_width_epx: LYRIC_BOX_WIDTH_MAX_EPX,
            next_line_offset_epx: NEXT_LINE_OFFSET_MIN_EPX,
            cover_margin_epx: COVER_MARGIN_MIN_EPX,
            lyric_edge_fade_epx: LYRIC_EDGE_FADE_MAX_EPX,
        };
        assert!(c.validate().is_empty());
    }

    // ---- 批次 4b：整列位移动画 ----

    #[test]
    fn batch4_motion_durations_are_ordered_and_shared_by_single_and_paired() {
        assert_eq!(LyricMotionDuration::default(), LyricMotionDuration::Normal);
        let m = LyricsMotionConfig::default();
        assert!(m.transition_enabled, "整列动画默认开启");
        assert_eq!(m.duration, LyricMotionDuration::Normal);

        let mut prev_single = 0;
        for d in LyricMotionDuration::ALL {
            assert_eq!(LyricMotionDuration::parse(d.as_str()), Some(d));
            assert!(!d.label().is_empty());
            let single = d.duration_ms(false);
            let paired = d.duration_ms(true);
            assert!(single > 0);
            assert_eq!(
                paired, single,
                "{d:?}：v2.4.6 起单行与成对行共用同一时长（换句与切歌同效）"
            );
            assert!(single > prev_single, "时长档位必须递增：{single} > {prev_single}");
            prev_single = single;
        }
        assert_eq!(LyricMotionDuration::Short.duration_ms(false), 180);
        assert_eq!(LyricMotionDuration::Normal.duration_ms(false), 300);
        assert_eq!(LyricMotionDuration::Long.duration_ms(false), 480);
        assert_eq!(LyricMotionDuration::Short.duration_ms(true), 180);
        assert_eq!(LyricMotionDuration::Normal.duration_ms(true), 300);
        assert_eq!(LyricMotionDuration::Long.duration_ms(true), 480);
    }

    #[test]
    fn batch4_spacing_and_motion_round_trip_toml_and_default_from_v6() {
        let mut c = Config::default();
        c.lyrics.spacing = LyricsSpacingConfig {
            preset: LyricSpacingPreset::Rich,
            cover_spectrum_gap_epx: 7,
            spectrum_lyrics_gap_epx: 5,
            lyric_box_width_epx: 180,
            next_line_offset_epx: 4,
            cover_margin_epx: 4,
            lyric_edge_fade_epx: 40,
        };
        c.lyrics.motion = LyricsMotionConfig {
            transition_enabled: false,
            duration: LyricMotionDuration::Long,
        };
        let s = toml::to_string_pretty(&c).unwrap();
        assert!(s.contains("preset = \"rich\""), "{s}");
        assert!(s.contains("duration = \"long\""), "{s}");
        let back: Config = toml::from_str(&s).unwrap();
        assert_eq!(back, c, "间距 / 动画设置必须能往返");

        // v6 配置里没有 [lyrics.spacing] / [lyrics.motion]：迁移后补默认值并提示。
        let mut migrated: Config = toml::from_str("version = 6\n[lyrics]\nenabled = true\n").unwrap();
        assert_eq!(migrated.lyrics.spacing, LyricsSpacingConfig::default());
        assert_eq!(migrated.lyrics.motion, LyricsMotionConfig::default());
        let m = migrated.migrate();
        assert!(matches!(m, Migration::Upgraded { from: 6, .. }), "{m:?}");
        match m {
            Migration::Upgraded { steps, .. } => {
                assert!(steps.iter().any(|s| s.contains("v6→v7")), "{steps:?}");
                assert!(steps.iter().any(|s| s.contains("间距")), "{steps:?}");
            }
            _ => unreachable!(),
        }
        assert_eq!(migrated.version, CONFIG_VERSION);
    }

    // ---- 批次 5：任务栏磨砂背景 ----

    #[test]
    fn batch5_background_defaults_are_documented() {
        let b = BackgroundConfig::default();
        assert_eq!(b.material, BackgroundMaterial::Transparent);
        assert!(!b.keep_when_idle);
        assert!(b.base_layer);
        assert!(b.cover_texture);
        assert_eq!(b.texture_opacity, BACKGROUND_TEXTURE_OPACITY_DEFAULT_PERCENT);
        assert_eq!(b.strength, BACKGROUND_STRENGTH_DEFAULT_PERCENT);
        assert_eq!(b.style, BackgroundStyle::Neutral);
        assert!(!b.coexist_hint_shown);

        // 常量钉死：这些是设置窗口默认档位与迁移文案里写的数字。
        assert_eq!(CONFIG_VERSION, 15);
        assert_eq!(BACKGROUND_STRENGTH_MIN_PERCENT, 0);
        assert_eq!(BACKGROUND_STRENGTH_MAX_PERCENT, 100);
        assert_eq!(BACKGROUND_STRENGTH_DEFAULT_PERCENT, 32);
        assert_eq!(BACKGROUND_TEXTURE_OPACITY_MIN_PERCENT, 0);
        assert_eq!(BACKGROUND_TEXTURE_OPACITY_MAX_PERCENT, 100);
        assert_eq!(BACKGROUND_TEXTURE_OPACITY_DEFAULT_PERCENT, 42);
        assert_eq!(Config::default().background, b);
        assert!(!b.clone().clamp(), "默认值本来就是合法的");
    }

    #[test]
    fn batch5_background_enums_parse_label_and_round_trip() {
        // 材质：两档、有序、parse 接受大小写与空白，未知值返回 None。
        assert_eq!(
            BackgroundMaterial::ALL,
            [BackgroundMaterial::Transparent, BackgroundMaterial::Frosted]
        );
        assert_eq!(BackgroundMaterial::default(), BackgroundMaterial::Transparent);
        for m in BackgroundMaterial::ALL {
            assert_eq!(BackgroundMaterial::parse(m.as_str()), Some(m));
            assert_eq!(
                BackgroundMaterial::parse(&format!("  {}  ", m.as_str().to_uppercase())),
                Some(m)
            );
            assert!(!m.label().is_empty());
            let toml = format!("[background]\nmaterial = \"{}\"\n", m.as_str());
            let c: Config = toml::from_str(&toml).unwrap();
            assert_eq!(c.background.material, m);
        }
        assert_eq!(BackgroundMaterial::Transparent.as_str(), "transparent");
        assert_eq!(BackgroundMaterial::Frosted.as_str(), "frosted");
        assert_eq!(BackgroundMaterial::Transparent.label(), "透明");
        assert_eq!(BackgroundMaterial::Frosted.label(), "磨砂");
        assert_eq!(BackgroundMaterial::parse("opaque"), None);
        assert_eq!(BackgroundMaterial::parse(""), None);

        // 风格：ALL 只含四个合法档位，不含 Invalid。
        assert_eq!(
            BackgroundStyle::ALL,
            [
                BackgroundStyle::Neutral,
                BackgroundStyle::Cool,
                BackgroundStyle::Warm,
                BackgroundStyle::Cover
            ]
        );
        assert_eq!(BackgroundStyle::default(), BackgroundStyle::Neutral);
        assert!(!BackgroundStyle::ALL.contains(&BackgroundStyle::Invalid));
        for s in BackgroundStyle::ALL {
            assert!(s.is_valid());
            assert_eq!(s.effective(), s);
            assert_eq!(BackgroundStyle::parse(s.as_str()), Some(s));
            assert_eq!(
                BackgroundStyle::parse(&format!(" {} ", s.as_str().to_uppercase())),
                Some(s)
            );
            assert!(!s.label().is_empty());
            let toml = format!("[background]\nstyle = \"{}\"\n", s.as_str());
            let c: Config = toml::from_str(&toml).unwrap();
            assert_eq!(c.background.style, s);
        }
        assert_eq!(BackgroundStyle::Neutral.as_str(), "neutral");
        assert_eq!(BackgroundStyle::Cool.as_str(), "cool");
        assert_eq!(BackgroundStyle::Warm.as_str(), "warm");
        assert_eq!(BackgroundStyle::Cover.as_str(), "cover");
        assert_eq!(BackgroundStyle::Neutral.label(), "中性");
        assert_eq!(BackgroundStyle::Cool.label(), "冷色");
        assert_eq!(BackgroundStyle::Warm.label(), "暖色");
        assert_eq!(BackgroundStyle::Cover.label(), "封面色");

        // Invalid：不合法、回落到中性、标签与中性一致、仍能解析 / 序列化（往返不丢）。
        assert!(!BackgroundStyle::Invalid.is_valid());
        assert_eq!(BackgroundStyle::Invalid.effective(), BackgroundStyle::Neutral);
        assert_eq!(BackgroundStyle::Invalid.label(), "中性");
        assert_eq!(BackgroundStyle::Invalid.as_str(), "invalid");
        assert_eq!(BackgroundStyle::parse("invalid"), Some(BackgroundStyle::Invalid));
        assert_eq!(BackgroundStyle::parse("neon-rainbow"), None);
        let mut c = Config::default();
        c.background.style = BackgroundStyle::Invalid;
        let s = toml::to_string(&c).unwrap();
        assert!(s.contains("style = \"invalid\""), "Invalid 应写成 \"invalid\"：\n{s}");
        let back: Config = toml::from_str(&s).unwrap();
        assert_eq!(back.background.style, BackgroundStyle::Invalid);
    }

    #[test]
    fn batch5_unknown_style_deserializes_to_invalid_then_validates_to_neutral() {
        let mut c: Config = toml::from_str("[background]\nstyle = \"neon-rainbow\"\n").unwrap();
        assert_eq!(
            c.background.style,
            BackgroundStyle::Invalid,
            "未知风格不能报错，要让整份配置能读出来"
        );
        let fixes = c.validate();
        assert_eq!(c.background.style, BackgroundStyle::Neutral);
        assert_eq!(fixes, vec!["背景风格无效，已回落到中性".to_string()]);
        assert!(c.validate().is_empty(), "回落之后再次校验必须安静");

        // 手改的 \"invalid\" 字符串也一样：反序列化为 Invalid，校验后回落中性。
        let mut c: Config = toml::from_str("[background]\nstyle = \"invalid\"\n").unwrap();
        assert_eq!(c.background.style, BackgroundStyle::Invalid);
        let fixes = c.validate();
        assert_eq!(c.background.style, BackgroundStyle::Neutral);
        assert_eq!(fixes, vec!["背景风格无效，已回落到中性".to_string()]);

        // 其它字段不受影响。
        let mut c: Config =
            toml::from_str("[background]\nstyle = \"???\"\nstrength = 70\nmaterial = \"frosted\"\n").unwrap();
        let fixes = c.validate();
        assert_eq!(fixes, vec!["背景风格无效，已回落到中性".to_string()]);
        assert_eq!(c.background.strength, 70);
        assert_eq!(c.background.material, BackgroundMaterial::Frosted);
    }

    #[test]
    fn batch5_missing_background_table_uses_defaults() {
        // 旧文件 / 空配置没有 [background]：整节取默认值。
        let c: Config = toml::from_str("version = 8\ntheme = \"dark\"\n").unwrap();
        assert_eq!(c.background, BackgroundConfig::default());
        let c: Config = toml::from_str("").unwrap();
        assert_eq!(c.background, BackgroundConfig::default());

        // 只写一部分字段：写了的生效，没写的保持默认（不能是 false / 0）。
        let c: Config = toml::from_str("[background]\nstrength = 60\n").unwrap();
        assert_eq!(c.background.strength, 60);
        assert_eq!(c.background.material, BackgroundMaterial::Transparent);
        assert!(!c.background.keep_when_idle);
        assert!(c.background.base_layer);
        assert!(c.background.cover_texture);
        assert_eq!(c.background.texture_opacity, BACKGROUND_TEXTURE_OPACITY_DEFAULT_PERCENT);
        assert_eq!(c.background.style, BackgroundStyle::Neutral);
        assert!(!c.background.coexist_hint_shown);
    }

    #[test]
    fn batch5_background_out_of_range_values_clamp_and_report() {
        let mut c = Config::default();
        c.background.strength = 250;
        c.background.texture_opacity = 251;
        let fixes = c.validate();
        assert_eq!(c.background.strength, BACKGROUND_STRENGTH_MAX_PERCENT);
        assert_eq!(c.background.texture_opacity, BACKGROUND_TEXTURE_OPACITY_MAX_PERCENT);
        assert_eq!(fixes.len(), 2, "两处越界都要有说明：{fixes:?}");
        assert_eq!(fixes[0], "背景浓度越界，已夹到 [0, 100]%，现值 100");
        assert_eq!(fixes[1], "背景纹理透明度越界，已夹到 [0, 100]%，现值 100");
        assert!(c.validate().is_empty(), "夹过一次后再次校验必须安静");

        // 直接对 BackgroundConfig 调 clamp：越界夹回并返回 true；合法区间返回 false。
        let mut b = BackgroundConfig {
            strength: 0,
            texture_opacity: 100,
            ..BackgroundConfig::default()
        };
        assert!(!b.clamp(), "0 与 100 是合法边界");
        b.strength = 101;
        b.texture_opacity = 101;
        assert!(b.clamp());
        assert_eq!(b.strength, 100);
        assert_eq!(b.texture_opacity, 100);
        assert!(!b.clamp());
        b.strength = 0;
        b.texture_opacity = 0;
        assert!(!b.clamp());

        // 边界值合法：校验不报任何背景相关问题。
        let mut c = Config::default();
        c.background.strength = BACKGROUND_STRENGTH_MIN_PERCENT;
        c.background.texture_opacity = BACKGROUND_TEXTURE_OPACITY_MIN_PERCENT;
        assert!(c.validate().is_empty(), "{:?}", c.validate());
        c.background.strength = BACKGROUND_STRENGTH_MAX_PERCENT;
        c.background.texture_opacity = BACKGROUND_TEXTURE_OPACITY_MAX_PERCENT;
        assert!(c.validate().is_empty(), "{:?}", c.validate());
    }

    #[test]
    fn batch5_v7_config_migrates_to_v8_with_background_defaults() {
        let mut c: Config =
            toml::from_str("version = 7\ntheme = \"dark\"\n[spectrum]\nband_count = 20\n[lyrics]\nenabled = false\n")
                .unwrap();
        assert_eq!(c.background, BackgroundConfig::default());

        let m = c.migrate();
        assert!(matches!(m, Migration::Upgraded { from: 7, .. }), "{m:?}");
        let steps = match m {
            Migration::Upgraded { steps, .. } => steps,
            other => panic!("期望 Upgraded，得到 {other:?}"),
        };
        let want = "v7→v8：新增任务栏磨砂背景设置（材质透明、空闲不显示、底色层与封面模糊纹理层开、纹理透明度 42%、背景浓度 32%、中性风格；共存提示未显示）";
        let want9 = "v8→v9：新增批次 6 附加项设置（全局快捷键关、无歌词结果缓存开，均取默认值）";
        let want10 = "v9→v10：新增媒体条场景与悬停显示时间等新字段（取默认值，不改旧设置）";
        let want11 = "v10→v11：旧版第 7 频谱样式归并为默认面积样式（其余设置不变）";
        let want12 = "v11→v12：歌词页颜色与主题解耦（旧「跟随主题」颜色归并为白色，两层不透明度改为绝对百分比、缺省补 100%/80%，其余设置不变）";
        let want13 = "v12→v13：新增设置窗口背景档位（玻璃 / 磨砂 / 不透明，默认磨砂）";
        let want14 = "v13→v14：新增播放来源选择策略与白名单（默认自动、不过滤任何来源）";
        let want15 =
            "v14→v15：新增歌词多源/本地库/双语/重试预算/管线灰度设置（默认网易云+QQ，酷狗/汽水关，其余取默认值）";
        assert_eq!(steps.len(), 8, "v7 差八档：{steps:?}");
        assert_eq!(steps[0], want);
        assert_eq!(steps[1], want9);
        assert_eq!(steps[2], want10);
        assert_eq!(steps[3], want11);
        assert_eq!(steps[4], want12);
        assert_eq!(steps[5], want13);
        assert_eq!(steps[6], want14);
        assert_eq!(steps[7], want15);
        assert_eq!(c.version, CONFIG_VERSION);
        assert_eq!(c.version, 15);
        // 迁移只改版本号与日志，不覆盖旧值。
        assert_eq!(c.theme, ThemeMode::Dark);
        assert_eq!(c.spectrum.band_count, 20);
        assert!(!c.lyrics.enabled);
        assert_eq!(c.background, BackgroundConfig::default());

        // 已经标成最新版的文件不再迁移。
        let mut c = Config::default().with_version(CONFIG_VERSION);
        assert_eq!(c.migrate(), Migration::UpToDate);
    }

    #[test]
    fn batch5_v8_background_round_trips_all_fields() {
        let c = Config {
            background: BackgroundConfig {
                material: BackgroundMaterial::Frosted,
                keep_when_idle: true,
                base_layer: false,
                cover_texture: true,
                texture_opacity: 77,
                strength: 64,
                style: BackgroundStyle::Cover,
                coexist_hint_shown: true,
            },
            ..Default::default()
        };
        let s = toml::to_string_pretty(&c).unwrap();
        assert!(s.contains("[background]"), "{s}");
        assert!(s.contains("material = \"frosted\""), "{s}");
        assert!(s.contains("style = \"cover\""), "{s}");
        assert!(s.contains("strength = 64"), "{s}");
        assert!(s.contains("texture_opacity = 77"), "{s}");
        let back: Config = toml::from_str(&s).unwrap();
        assert_eq!(back, c, "背景设置必须能整份往返");
        assert_eq!(back.background, c.background);
        assert_eq!(back.version, CONFIG_VERSION);

        // 四档风格逐个往返（含默认档）。
        for style in BackgroundStyle::ALL {
            let mut c = Config::default();
            c.background.style = style;
            c.background.material = BackgroundMaterial::Frosted;
            let s = toml::to_string_pretty(&c).unwrap();
            let back: Config = toml::from_str(&s).unwrap();
            assert_eq!(back.background.style, style);
            assert_eq!(back, c);
        }
    }

    #[test]
    fn batch5_invalid_style_and_out_of_range_values_are_all_reported() {
        let mut c: Config = toml::from_str(
            "version = 8\n[background]\nstyle = \"blood-moon\"\nstrength = 200\ntexture_opacity = 201\n",
        )
        .unwrap();
        assert_eq!(c.background.style, BackgroundStyle::Invalid);
        let fixes = c.validate();
        assert_eq!(c.background.style, BackgroundStyle::Neutral);
        assert_eq!(c.background.strength, 100);
        assert_eq!(c.background.texture_opacity, 100);
        assert_eq!(
            fixes,
            vec![
                "背景风格无效，已回落到中性".to_string(),
                "背景浓度越界，已夹到 [0, 100]%，现值 100".to_string(),
                "背景纹理透明度越界，已夹到 [0, 100]%，现值 100".to_string(),
            ],
            "顺序：风格 → 浓度 → 纹理透明度"
        );
        assert!(c.validate().is_empty(), "修好后再校验必须安静");
        // 没写的字段保持默认（不能因为出错被清零）。
        assert_eq!(c.background.material, BackgroundMaterial::Transparent);
        assert!(c.background.base_layer);
        assert!(c.background.cover_texture);
        assert!(!c.background.keep_when_idle);
        assert!(!c.background.coexist_hint_shown);
    }

    // ---- 批次 6：附加项开关 ----

    #[test]
    fn batch6_defaults_keep_existing_appearance() {
        let c = Config::default();
        // 剩余开关默认：快捷键关、无歌词缓存开。
        assert!(!c.hotkeys.enabled);
        assert!(c.lyrics.cache_no_lyrics);
        assert_eq!(CONFIG_VERSION, 15);
        assert_eq!(HotkeysConfig::default(), HotkeysConfig { enabled: false });
    }

    #[test]
    fn batch6_v8_config_migrates_to_v9_with_addon_defaults() {
        let mut c: Config = toml::from_str("version = 8\ntheme = \"dark\"\n[lyrics]\nenabled = true\n").unwrap();
        assert!(!c.hotkeys.enabled);
        assert!(c.lyrics.cache_no_lyrics);

        let m = c.migrate();
        assert!(matches!(m, Migration::Upgraded { from: 8, .. }), "{m:?}");
        match m {
            Migration::Upgraded { steps, .. } => {
                assert_eq!(
                    steps,
                    vec![
                        "v8→v9：新增批次 6 附加项设置（全局快捷键关、无歌词结果缓存开，均取默认值）"
                            .to_string(),
                        "v9→v10：新增媒体条场景与悬停显示时间等新字段（取默认值，不改旧设置）"
                            .to_string(),
                        "v10→v11：旧版第 7 频谱样式归并为默认面积样式（其余设置不变）"
                            .to_string(),
                        "v11→v12：歌词页颜色与主题解耦（旧「跟随主题」颜色归并为白色，两层不透明度改为绝对百分比、缺省补 100%/80%，其余设置不变）"
                            .to_string(),
                        "v12→v13：新增设置窗口背景档位（玻璃 / 磨砂 / 不透明，默认磨砂）".to_string(),
                        "v13→v14：新增播放来源选择策略与白名单（默认自动、不过滤任何来源）".to_string(),
                    "v14→v15：新增歌词多源/本地库/双语/重试预算/管线灰度设置（默认网易云+QQ，酷狗/汽水关，其余取默认值）".to_string(),
                    ]
                );
            }
            _ => unreachable!(),
        }
        assert_eq!(c.version, 15);
        assert_eq!(c.theme, ThemeMode::Dark);
        assert!(c.lyrics.enabled);
    }

    #[test]
    fn batch6_v9_addon_fields_round_trip() {
        let mut c = Config::default();
        c.hotkeys.enabled = true;
        c.lyrics.cache_no_lyrics = false;
        let s = toml::to_string_pretty(&c).unwrap();
        assert!(s.contains("[hotkeys]"), "{s}");
        assert!(!s.contains("cover_tint"), "已删除的染色开关不得再写回：{s}");
        let back: Config = toml::from_str(&s).unwrap();
        assert_eq!(back, c);
        assert_eq!(back.version, 15);
        // 缺字段的旧文件仍能读：按默认值补齐。
        let old: Config = toml::from_str("version = 8\n").unwrap();
        assert_eq!(old.hotkeys, HotkeysConfig::default());
        assert!(old.lyrics.cache_no_lyrics);
    }

    // ---- 批次 5（v10）：媒体条场景 / 柔光 ----

    #[test]
    fn batch5_v10_media_bar_defaults_and_enum() {
        let c = Config::default();
        assert_eq!(c.media_bar, MediaBarConfig::default());
        assert_eq!(c.media_bar.scene, MediaBarScene::Stillwater);
        assert!(c.media_bar.cover_glow, "封面柔光默认开");
        assert!(!c.lyrics.hover_time, "悬停显示时间默认关");
        assert_eq!(MediaBarScene::ALL, [MediaBarScene::Stillwater], "只保留静水");
        assert_eq!(MediaBarScene::ALL.len(), 1);
        assert_eq!(MediaBarScene::default(), MediaBarScene::Stillwater);
        for s in MediaBarScene::ALL {
            assert_eq!(MediaBarScene::parse(s.as_str()), Some(s));
            assert!(!s.label().is_empty());
            let back: Config = toml::from_str(&format!("[media_bar]\nscene = \"{}\"", s.as_str())).unwrap();
            assert_eq!(back.media_bar.scene, s);
        }
        assert_eq!(MediaBarScene::parse("unknown"), None);
        assert_eq!(MediaBarScene::parse(" StillWater "), Some(MediaBarScene::Stillwater));
        assert_eq!(MediaBarScene::Stillwater.as_str(), "stillwater");
        assert_eq!(MediaBarScene::Stillwater.label(), "静水");
    }

    #[test]
    fn legacy_media_bar_scenes_deserialize_to_stillwater() {
        // 旧配置里的 nightflight / daylight 都由 serde alias 归并为 Stillwater，不能加载失败。
        for old in ["nightflight", "daylight"] {
            let mut c: Config = toml::from_str(&format!(
                "version = 11\n[media_bar]\nscene = \"{old}\"\ncover_glow = false\nbottom_wave = false\n"
            ))
            .expect("旧场景字符串必须能加载");
            assert_eq!(c.media_bar.scene, MediaBarScene::Stillwater, "旧场景 {old} 归并为静水");
            assert!(!c.media_bar.cover_glow, "其它字段保持旧值");
            let m = c.migrate();
            assert!(matches!(m, Migration::Upgraded { from: 11, .. }), "{m:?}");
            let out = toml::to_string_pretty(&c).unwrap();
            assert!(out.contains("scene = \"stillwater\""), "{out}");
            assert!(!out.contains(old), "写回时不得再出现旧场景名：{out}");
            assert!(!out.contains("bottom_wave"), "旧叠加层键写回时消失：{out}");
            let back: Config = toml::from_str(&out).unwrap();
            assert_eq!(back.media_bar.scene, MediaBarScene::Stillwater);
            assert!(!back.media_bar.cover_glow);
        }
    }

    #[test]
    fn legacy_removed_keys_bottom_wave_and_cover_tints_are_ignored() {
        let src = r#"version = 11
cover_tint = true
avoid_icons = false
lyric_cur_epx = 21

[lyrics]
current_line_cover_tint = true
cache_no_lyrics = false

[media_bar]
scene = "daylight"
cover_glow = false
lyric_shroud = true
bottom_wave = true
"#;
        let mut c: Config = toml::from_str(src).expect("含已删除键的旧配置必须能加载，不能报错");
        assert_eq!(c.version, 11);
        assert_eq!(c.media_bar.scene, MediaBarScene::Stillwater);
        assert!(!c.media_bar.cover_glow, "其它旧值必须保留");
        assert_eq!(
            c.media_bar,
            MediaBarConfig {
                scene: MediaBarScene::Stillwater,
                cover_glow: false,
            },
            "已删除的 lyric_shroud 键必须被忽略，只剩 scene / cover_glow"
        );
        assert!(!c.lyrics.cache_no_lyrics, "其它旧值必须保留");
        assert!(!c.avoid_icons);
        assert_eq!(c.lyric_cur_epx, 21);
        let m = c.migrate();
        assert!(matches!(m, Migration::Upgraded { from: 11, .. }), "{m:?}");
        let out = toml::to_string_pretty(&c).unwrap();
        assert!(!out.contains("bottom_wave"), "旧叠加层键不得写回：{out}");
        assert!(!out.contains("cover_tint"), "旧染色开关不得写回：{out}");
        assert!(!out.contains("lyric_shroud"), "已删除的歌词护罩键不得写回：{out}");
        let back: Config = toml::from_str(&out).unwrap();
        assert_eq!(back, c, "写回再读必须完全一致");
        assert_eq!(back.media_bar.scene, MediaBarScene::Stillwater);
        assert!(!back.media_bar.cover_glow);
        assert!(!back.lyrics.cache_no_lyrics);
        assert!(!back.avoid_icons);
        assert_eq!(back.lyric_cur_epx, 21);
    }

    #[test]
    fn removed_lyric_shroud_key_is_ignored_whatever_its_value_and_never_written_back() {
        // 歌词护罩已整体删除：旧配置里的 `media_bar.lyric_shroud` 无论写没写、写什么值，
        // 读取都不报错、不生效，写回也不再出现。
        for raw in ["true", "false", "\"yes\""] {
            let c: Config = toml::from_str(&format!(
                "version = 13\n[media_bar]\nscene = \"stillwater\"\ncover_glow = false\nlyric_shroud = {raw}\n"
            ))
            .unwrap_or_else(|e| panic!("旧 lyric_shroud = {raw} 必须被忽略而不报错：{e}"));
            assert_eq!(
                c.media_bar,
                MediaBarConfig {
                    scene: MediaBarScene::Stillwater,
                    cover_glow: false,
                },
                "lyric_shroud = {raw} 不得影响 scene / cover_glow"
            );
            let out = toml::to_string_pretty(&c).unwrap();
            assert!(!out.contains("lyric_shroud"), "已删除的歌词护罩键不得写回：{out}");
            let back: Config = toml::from_str(&out).unwrap();
            assert_eq!(back, c, "写回再读必须完全一致");
        }
    }

    #[test]
    fn batch5_v11_spectrum_is_back_to_six_styles_and_legacy_bottom_wave_aliases_area() {
        // v11：六种样式与顺序恢复为批次 2 的原值；默认仍是面积。
        assert_eq!(
            SpectrumStyle::ALL,
            [
                SpectrumStyle::Bars,
                SpectrumStyle::Wave,
                SpectrumStyle::Pixels,
                SpectrumStyle::Mirror,
                SpectrumStyle::Dots,
                SpectrumStyle::Area,
            ]
        );
        assert_eq!(SpectrumStyle::default(), SpectrumStyle::Area);
        assert_eq!(SpectrumStyle::Area.as_str(), "area");
        assert_eq!(SpectrumStyle::Area.label(), "面积");
        assert_eq!(SpectrumStyle::parse("bottom_wave"), None, "不再是可选频谱样式");
        assert_eq!(SpectrumStyle::parse("bottom-wave"), None, "serde/parse 口径是下划线");
        // 旧配置的 `bottom_wave` 只读兼容：归并为默认面积样式；enabled 与其它字段原样保留，
        // 已删除的 `media_bar.bottom_wave` 键被 serde 忽略。
        let legacy: Config =
            toml::from_str("[spectrum]\nstyle = \"bottom_wave\"\nenabled = true\n[media_bar]\nbottom_wave = false\ncover_glow = false\n")
                .unwrap();
        assert_eq!(legacy.spectrum.style, SpectrumStyle::Area);
        assert!(legacy.spectrum.enabled, "主频谱保持开启");
        assert!(!legacy.media_bar.cover_glow, "其它字段保持旧值");
        let out = toml::to_string_pretty(&legacy).unwrap();
        assert!(out.contains("style = \"area\""), "{out}");
        assert!(!out.contains("bottom_wave"), "旧叠加层键不得写回：{out}");
        let back: Config = toml::from_str(&out).unwrap();
        assert_eq!(back.spectrum.style, SpectrumStyle::Area);
        assert!(!back.media_bar.cover_glow);
    }

    #[test]
    fn batch5_v10_config_migrates_to_v11_folding_legacy_spectrum_style() {
        let mut c: Config = toml::from_str(
            "version = 10\n[spectrum]\nstyle = \"bottom_wave\"\nenabled = true\nband_count = 24\ncolor_source = \"foreground\"\n[media_bar]\ncover_glow = false\nbottom_wave = false\n",
        )
        .unwrap();
        assert_eq!(c.spectrum.style, SpectrumStyle::Area, "旧样式先归并到默认面积");
        let m = c.migrate();
        assert!(matches!(m, Migration::Upgraded { from: 10, .. }), "{m:?}");
        match m {
            Migration::Upgraded { steps, .. } => assert_eq!(
                steps,
                vec![
                    "v10→v11：旧版第 7 频谱样式归并为默认面积样式（其余设置不变）".to_string(),
                    "v11→v12：歌词页颜色与主题解耦（旧「跟随主题」颜色归并为白色，两层不透明度改为绝对百分比、缺省补 100%/80%，其余设置不变）".to_string(),
                    "v12→v13：新增设置窗口背景档位（玻璃 / 磨砂 / 不透明，默认磨砂）".to_string(),
                    "v13→v14：新增播放来源选择策略与白名单（默认自动、不过滤任何来源）".to_string(),
                    "v14→v15：新增歌词多源/本地库/双语/重试预算/管线灰度设置（默认网易云+QQ，酷狗/汽水关，其余取默认值）".to_string(),
                ]
            ),
            _ => unreachable!(),
        }
        assert_eq!(c.version, 15);
        assert_eq!(c.spectrum.style, SpectrumStyle::Area);
        assert!(c.spectrum.enabled);
        assert_eq!(c.spectrum.band_count, 24);
        assert!(!c.media_bar.cover_glow);
        let out = toml::to_string_pretty(&c).unwrap();
        assert!(out.contains("style = \"area\""), "{out}");
        assert!(!out.contains("bottom_wave"), "已删除的叠加层键不得写回：{out}");
    }

    #[test]
    fn batch5_v9_config_migrates_to_v10_keeping_every_old_value() {
        // 模拟真实 v9 文件：只写了旧版本认可的全部字段。
        let src = r#"version = 9
visible = false
theme = "dark"
cover_tint = true
avoid_icons = false
lyric_cur_epx = 21

[background]
material = "frosted"
keep_when_idle = true

[spectrum]
style = "pixels"
band_count = 20
color_source = "foreground"
height_percent = 80

[lyrics]
enabled = true
cache_no_lyrics = false

[hotkeys]
enabled = true
"#;
        let mut c: Config = toml::from_str(src).unwrap();
        assert_eq!(c.version, 9);
        assert_eq!(c.media_bar, MediaBarConfig::default(), "缺省由 serde 补默认");
        assert!(!c.lyrics.hover_time);
        let before = c.clone();

        let m = c.migrate();
        assert!(matches!(m, Migration::Upgraded { from: 9, .. }), "{m:?}");
        match m {
            Migration::Upgraded { steps, .. } => assert_eq!(
                steps,
                vec![
                    "v9→v10：新增媒体条场景与悬停显示时间等新字段（取默认值，不改旧设置）".to_string(),
                    "v10→v11：旧版第 7 频谱样式归并为默认面积样式（其余设置不变）".to_string(),
                    "v11→v12：歌词页颜色与主题解耦（旧「跟随主题」颜色归并为白色，两层不透明度改为绝对百分比、缺省补 100%/80%，其余设置不变）".to_string(),
                    "v12→v13：新增设置窗口背景档位（玻璃 / 磨砂 / 不透明，默认磨砂）".to_string(),
                    "v13→v14：新增播放来源选择策略与白名单（默认自动、不过滤任何来源）".to_string(),
                    "v14→v15：新增歌词多源/本地库/双语/重试预算/管线灰度设置（默认网易云+QQ，酷狗/汽水关，其余取默认值）".to_string(),
                ]
            ),
            _ => unreachable!(),
        }
        assert_eq!(c.version, CONFIG_VERSION);
        // 迁移不改任何旧字段。
        assert_eq!(
            Config {
                version: before.version,
                ..c.clone()
            },
            before
        );
        // 旧值逐项复核。
        assert!(!c.visible);
        assert_eq!(c.theme, ThemeMode::Dark);
        assert!(!c.avoid_icons);
        assert_eq!(c.lyric_cur_epx, 21);
        assert_eq!(c.background.material, BackgroundMaterial::Frosted);
        assert!(c.background.keep_when_idle);
        assert_eq!(c.spectrum.style, SpectrumStyle::Pixels);
        assert_eq!(c.spectrum.band_count, 20);
        assert_eq!(c.spectrum.height_percent, 80);
        assert!(!c.lyrics.cache_no_lyrics);
        assert!(c.hotkeys.enabled);

        // 首次写回：只多出 version、[media_bar] 两键、hover_time 与 settings_backdrop。
        let out = toml::to_string_pretty(&c).unwrap();
        assert!(out.contains("version = 15"), "{out}");
        assert!(out.contains("[media_sources]"), "{out}");
        assert!(out.contains("settings_backdrop = \"frosted\""), "{out}");
        assert!(out.contains("[media_bar]"), "{out}");
        assert!(out.contains("scene = \"stillwater\""), "{out}");
        assert!(out.contains("cover_glow = true"), "{out}");
        assert!(!out.contains("lyric_shroud"), "已删除的歌词护罩键不得写回：{out}");
        assert!(out.contains("hover_time = false"), "{out}");
        assert!(!out.contains("bottom_wave"), "已删除的叠加层键不得写回：{out}");
        assert!(!out.contains("cover_tint"), "已删除的染色开关不得写回：{out}");
        let mut back: Config = toml::from_str(&out).unwrap();
        assert_eq!(back, c, "写回再读必须完全一致");
        assert_eq!(back.migrate(), Migration::UpToDate);
        // 旧值一个没丢。
        assert_eq!(back.spectrum.style, SpectrumStyle::Pixels);
        assert_eq!(back.lyric_cur_epx, 21);
        assert_eq!(back.background.material, BackgroundMaterial::Frosted);
    }

    #[test]
    fn batch5_v10_new_fields_round_trip() {
        let mut c = Config {
            media_bar: MediaBarConfig {
                scene: MediaBarScene::Stillwater,
                cover_glow: false,
            },
            ..Default::default()
        };
        c.lyrics.hover_time = true;
        c.spectrum.style = SpectrumStyle::Dots;
        let s = toml::to_string_pretty(&c).unwrap();
        assert!(s.contains("scene = \"stillwater\""), "{s}");
        assert!(s.contains("hover_time = true"), "{s}");
        assert!(s.contains("style = \"dots\""), "{s}");
        assert!(!s.contains("bottom_wave"), "{s}");
        let back: Config = toml::from_str(&s).unwrap();
        assert_eq!(back, c);
        assert_eq!(back.media_bar.scene, MediaBarScene::Stillwater);
        assert!(!back.media_bar.cover_glow);
        assert!(back.lyrics.hover_time);
        assert_eq!(back.spectrum.style, SpectrumStyle::Dots);
        let mut c2 = back.clone();
        assert!(c2.validate().is_empty(), "{:?}", c2.validate());
    }

    // ---- v13：设置窗口背景三档 + 迁移 ----

    #[test]
    fn v13_settings_backdrop_defaults_parse_and_round_trip() {
        assert_eq!(SettingsBackdrop::default(), SettingsBackdrop::Frosted, "默认磨砂");
        assert_eq!(SettingsBackdrop::ALL.len(), 3);
        assert_eq!(
            SettingsBackdrop::ALL,
            [
                SettingsBackdrop::Glass,
                SettingsBackdrop::Frosted,
                SettingsBackdrop::Opaque
            ]
        );
        for (variant, name, label) in [
            (SettingsBackdrop::Glass, "glass", "玻璃"),
            (SettingsBackdrop::Frosted, "frosted", "磨砂"),
            (SettingsBackdrop::Opaque, "opaque", "不透明"),
        ] {
            assert_eq!(variant.as_str(), name);
            assert_eq!(variant.label(), label);
            assert_eq!(SettingsBackdrop::parse(name), Some(variant));
            assert_eq!(
                SettingsBackdrop::parse(&format!("  {}  ", name.to_uppercase())),
                Some(variant)
            );
        }
        assert_eq!(SettingsBackdrop::parse("mica"), None);
        assert_eq!(SettingsBackdrop::parse("acrylic"), None, "不允许 Mica / Acrylic");

        let mut c = Config::default();
        assert_eq!(c.settings_backdrop, SettingsBackdrop::Frosted);
        for variant in SettingsBackdrop::ALL {
            c.settings_backdrop = variant;
            let s = toml::to_string_pretty(&c).unwrap();
            assert!(
                s.contains(&format!("settings_backdrop = \"{}\"", variant.as_str())),
                "{s}"
            );
            let mut back: Config = toml::from_str(&s).unwrap();
            assert_eq!(back.settings_backdrop, variant);
            assert_eq!(back.version, CONFIG_VERSION);
            assert!(back.validate().is_empty());
        }
    }

    #[test]
    fn v12_config_migrates_to_v13_with_frosted_backdrop() {
        let mut c: Config = toml::from_str("version = 12\ntheme = \"dark\"\nsettings_backdrop = \"opaque\"\n").unwrap();
        assert_eq!(c.version, 12);
        assert_eq!(c.settings_backdrop, SettingsBackdrop::Opaque, "显式写过的档位须保留");
        let m = c.migrate();
        assert!(matches!(m, Migration::Upgraded { from: 12, .. }), "{m:?}");
        assert_eq!(
            m,
            Migration::Upgraded {
                from: 12,
                steps: vec![
                    "v12→v13：新增设置窗口背景档位（玻璃 / 磨砂 / 不透明，默认磨砂）".to_string(),
                    "v13→v14：新增播放来源选择策略与白名单（默认自动、不过滤任何来源）".to_string(),
                    "v14→v15：新增歌词多源/本地库/双语/重试预算/管线灰度设置（默认网易云+QQ，酷狗/汽水关，其余取默认值）".to_string(),
                ]
            }
        );
        assert_eq!(c.version, CONFIG_VERSION);
        assert_eq!(c.settings_backdrop, SettingsBackdrop::Opaque, "迁移不改旧值");
        assert_eq!(c.theme, ThemeMode::Dark);
        assert_eq!(c.migrate(), Migration::UpToDate);

        // 缺字段的 v12 文件：serde 补默认「磨砂」，迁移只加一行步骤。
        let mut old: Config = toml::from_str("version = 12\ntheme = \"light\"\n").unwrap();
        assert_eq!(old.settings_backdrop, SettingsBackdrop::Frosted);
        assert!(matches!(old.migrate(), Migration::Upgraded { from: 12, .. }));
        assert_eq!(old.version, CONFIG_VERSION);
        assert_eq!(old.theme, ThemeMode::Light);
    }

    // ---- v14：播放来源策略与白名单（v2.7.0 · S6）----

    #[test]
    fn v14_media_sources_defaults_parse_and_round_trip() {
        let c = Config::default();
        assert_eq!(c.media_sources.selection, SourceSelectionMode::Automatic);
        assert!(!c.media_sources.whitelist_enabled, "默认不过滤任何来源");
        assert!(c.media_sources.allowed_sources.is_empty());
        assert!(c.media_sources.manual_source.is_none());

        let mut c = Config::default();
        c.media_sources.selection = SourceSelectionMode::LatestSession;
        let s = toml::to_string_pretty(&c).unwrap();
        assert!(s.contains("[media_sources]"), "{s}");
        assert!(s.contains("latest_session"), "{s}");
        let back: Config = toml::from_str(&s).unwrap();
        assert_eq!(back, c, "最近会话模式必须能整份往返");

        let mut c = Config::default();
        c.media_sources.selection = SourceSelectionMode::PreferredApplication {
            source_id: "spotify".into(),
        };
        c.media_sources.whitelist_enabled = true;
        c.media_sources.allowed_sources = vec!["spotify".into(), "cloudmusic".into()];
        c.media_sources.manual_source = Some("cloudmusic".into());
        let s = toml::to_string_pretty(&c).unwrap();
        let back: Config = toml::from_str(&s).unwrap();
        assert_eq!(back, c, "偏好应用与白名单必须能整份往返");
        assert!(back.media_sources.whitelist_enabled);
        assert_eq!(back.media_sources.allowed_sources, vec!["spotify", "cloudmusic"]);
        assert_eq!(back.media_sources.manual_source.as_deref(), Some("cloudmusic"));

        // 缺字段的旧文件：按默认值补齐（自动、不过滤）。
        let old: Config = toml::from_str("version = 13\ntheme = \"dark\"\n").unwrap();
        assert_eq!(old.media_sources, MediaSourcesConfig::default());
        assert_eq!(old.version, 13);
        let mut migrated = old;
        assert!(matches!(migrated.migrate(), Migration::Upgraded { from: 13, .. }));
        assert_eq!(migrated.version, CONFIG_VERSION);
        assert_eq!(migrated.media_sources, MediaSourcesConfig::default());
        assert!(migrated.validate().is_empty());
    }
}
