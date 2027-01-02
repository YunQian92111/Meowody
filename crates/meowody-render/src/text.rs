// SPDX-License-Identifier: GPL-3.0-only
//! 文字绘制：`cosmic-text` 排版 + `glyphon` 上传字形并绘制。
//!
//! # 为什么这样分层
//!
//! `Scene` 只存**要画什么文字**（[`TextItem`]：内容、字号、颜色、矩形），
//! 不存字形。排版与 atlas 管理都在本模块——因为：
//!
//! 1. `cosmic-text::Buffer` 需要 `&mut FontSystem`，不能塞进纯数据的 `Scene`；
//! 2. 排版结果是每帧要重建的（文本变了就要重排），而 `Scene` 是逐帧清空复用的；
//! 3. `TextRenderer` 持有 GPU 资源，只能在渲染线程里。
//!
//! # 已在 spike 中验证
//!
//! - `TextRenderer::prepare` + `render` 能在**离屏纹理**的 `RenderPass` 里跑通；
//! - CJK（中文 + 日文假名）能真的画出字形（892 个文字像素），不是豆腐块；
//! - 回读出来的像素里能看到文字。
//!
//! # 竖排（关键风险点）
//!
//! cosmic-text 不做竖排排版。本模块的落法是：
//! **横排时直接按矩形排版；竖排时把整块文字先按旋转后的包围盒排版，
//! 再用 `rotation_deg` 在绘制阶段做 90° 变换**。
//!
//! 具体做法见 [`TextLayer::prepare`] 里对 `rotation_deg` 的处理——
//! glyphon 的 `TextArea` 不支持逐字形旋转，因此竖排走的是
//! 「按横排排版 → 用 `scale` + 位置把字形摆到旋转后的位置」这条路，
//! 代价是每个字形要单独一个 `TextArea`。**这是本模块最慢的路径**，
//! 因此只在竖排（`rotation_deg != 0`）时启用；横排仍是单块 `TextArea`。

use std::collections::HashMap;

use cosmic_text::{Attrs, Buffer, Family, FontSystem, Metrics, Shaping, SwashCache, Weight};
use glyphon::{Cache, Color, Resolution, TextArea, TextAtlas, TextBounds, TextRenderer, Viewport};
use wgpu::{Device, MultisampleState, Queue, TextureFormat};

use crate::color::Rgba8;
use crate::lyric_view::{
    GlyphEffectParams, GlyphPos, LyricColorInput, LyricColors, LyricEffectConfig, LyricFillStyle, LyricWordSpan,
};
use meowody_core::Rect;

/// 一个要画的文字项。
#[derive(Debug, Clone, PartialEq)]
pub struct TextItem {
    /// 文本内容。
    pub text: String,
    /// 字号（物理像素）。
    pub font_px: f32,
    /// 行高（物理像素）。
    pub line_px: f32,
    /// 颜色。
    pub color: Rgba8,
    /// 排版矩形（物理像素，屏幕朝向坐标）。
    pub rect: Rect,
    /// 可选的「可见裁剪窗」（物理像素，屏幕朝向坐标）。
    ///
    /// 默认 `None` = 用 [`Self::rect`] 自身当裁剪界。给 `Some` 时：
    /// - **排版原点仍是 `rect`**（文字从 `rect` 的左上角开始排、按 `rect` 定宽高）；
    /// - **只把 `glyphon` 的 `TextBounds` 换成这个窗口**（四边裁像素）。
    ///
    /// # 为什么需要它
    ///
    /// 竖排歌词滚动时，最上面那一格常常「只露出一截」：它的排版原点已经滑到
    /// 槽顶之上（负数 / 小于 `slot.y`），但下半截仍然可见。若直接把排版矩形裁成
    /// 「槽与格子的交集」，这一格的 `rect.y` 会被钉在槽顶 —— 字不跟着滚，
    /// 后面的格子却往上走，于是后面的字**盖在第一个字上面**（真机缺陷，v1.5）。
    /// 正确的做法是把「从哪里开始排」（`rect`）与「裁到哪里」（`clip_rect`）分开：
    /// `rect.y` 跟着游标滚，`clip_rect.y` 恒等于槽顶。
    pub clip_rect: Option<Rect>,
    /// 对齐方式。
    pub align: TextAlign,
    /// 水平位置比例（0.0 = 左、0.5 = 居中、1.0 = 右）：给「逐帧连续移动的居中」
    /// 这类动画用；`None` = 退回 [`Self::align`] 的三档枚举。
    ///
    /// 只在非滚动时生效：实际左边界是
    /// `rect.x + (rect.w - measured_w).max(0) * clamp(ratio, 0..=1)`。
    /// 与 `align` 一样**不进排版缓存**：它只改第二趟的 `TextArea.left`，
    /// 不改排版本身，所以逐帧变化的 ratio 不会让缓存每帧重排。
    pub align_ratio: Option<f32>,
    /// 超长策略。
    pub overflow: Overflow,
    /// 竖排（字形正立，一列一列往左排）。
    ///
    /// `true` 时本项**不参与整幅旋转**，直接在最终坐标系里按竖排排版：
    /// 每个字自成一格、自上而下，列与列从右往左。
    ///
    /// # 为什么不是「整幅旋转 + 字形预旋转」
    ///
    /// 整幅旋转只改坐标系、不改字形朝向：横排的一行字转 90° 之后，
    /// 每个字形都是**躺着**的（实测真机截图就是这样，人要歪头才能读）。
    /// 要把字摆正，唯一的办法是**按竖向排版**——字形本来就正的，
    /// 让它沿 y 向下排即可，根本不需要旋转。
    ///
    /// 这也解释了当初为什么选「整幅旋转」：那时担心的是
    /// 「在 48px 窄条里直接排版会被逐字折行」。逐字折行确实不能要，
    /// 但**逐字竖排**要的正是它——两者的差别在于排版时是否给了
    /// 一行塞多个字的宽度，以及是否把字按行读。见 [`vertical_columns`]。
    pub vertical: bool,
    /// 旋转层方向覆盖（`None` = 跟随 [`Scene::rotation_deg`]，`Some(±90)` = 固定方向）。
    ///
    /// 只对竖排场景里 `vertical == false` 的项生效；横排场景（`rotation_deg == 0`）
    /// 忽略。右侧任务栏的旋转层默认是逆时针 `-90`，用于 hover 时间小字等需要跟随
    /// 任务栏朝向的文字；英文歌词旋转段则用 `Some(90)` 固定为顺时针，与左侧任务栏
    /// 的阅读方向一致（用户裁决：右侧英文歌词的旋转和长句跑马灯方向都要和左侧一样）。
    pub rotation_override_deg: Option<i32>,
    /// 滚动偏移（物理像素，≥0）。
    ///
    /// AC-5.5：「当前行超长时滚动（左侧裁切、末端可见）」。
    /// 这个值由调用方按时间算出来（跑马灯的进度），但**不是最终位移**——
    /// [`TextLayer::prepare`] 会把它夹到 `(measured_w - rect.w).max(0)`：
    /// 文字放得下时偏移自动归零，放不下时最多移到「末端刚好贴齐右边界」。
    /// 这样调用方不必先测量再决定要不要滚，少一次排版。
    pub scroll_px: f32,
    /// 单行排版（不自动折行），超宽时允许溢出。
    ///
    /// # 为什么必须有这个字段
    ///
    /// cosmic-text 默认按 `max_w` **自动折行**，于是 `measured_w` 永远 ≤ `max_w`，
    /// 「超宽多少」这个信息就丢了——`scroll_px` 会被夹成 0，滚动**一次都不会发生**。
    /// 实测症状：`text_marquee` 的 `scrolling_to_the_end_makes_the_tail_visible`
    /// 报 `right=0`，即末端永远看不到，而界面上的长歌词只是被折成了两行。
    ///
    /// 置 `true` 时排版器改用 `Wrap::None`，并按真实文本宽度测量。
    /// 歌词当前行（AC-5.5）用它；下一行仍用默认折行 + 省略号。
    pub single_line: bool,
    /// 逐字擦亮的边界（0..=1）：**前 `ceil(字数 × lit_fraction)` 个字**用
    /// [`Self::lit_color`] 画，其余用 [`Self::color`]。
    ///
    /// `None` = 没有逐字信息，整行用 `color`（v0.3 的行为）。
    ///
    /// # 为什么是「按字数比例」而不是「按字宽比例」
    ///
    /// 中文字是方块，按宽算与按字数算等价；但英文/数字是变宽的，
    /// 按宽算会让「已经唱了 3 个字」与实际点亮的字对不上。
    /// 上游（`meowody_lyrics::Lyrics::word_progress`）给的正是**按字数加权**的比例，
    /// 两边口径必须一致，否则逐字会漂。
    ///
    /// # 为什么不是「点亮到第几个字符」这种整数
    ///
    /// 上游的 `word_progress` 在段内是线性的（一段 4 个字的 `hoho` 唱到一半
    /// 应当亮 2 个字）。取整这一步放在渲染层做一次即可 ——
    /// 上游给浮点数、下游取整，中间不再来回转换。
    pub lit_fraction: Option<f32>,
    /// 已唱过的部分的颜色。`lit_fraction` 为 `None` 时忽略。
    pub lit_color: Rgba8,
    /// 软逐字擦亮的过渡带宽度，单位是 `font_px` 的比例（0.10 = 十分之一 em）。
    ///
    /// `0.0`（默认）或非有限值 = 旧的 rich-text 硬切（[`Self::karaoke_split`]）；
    /// `> 0.0` 且 `lit_fraction` 为 `Some(progress)` 时走软擦亮：排版只用
    /// `set_text`（不把颜色烘进 `glyph.color`），绘制时按字符下标算光标、
    /// 在光标两侧的过渡带里按 1px 一列裁出多个 `TextArea` 做混色。
    pub karaoke_soft_em: f32,
    /// 真实词段 / 字形级进度（L5）。
    ///
    /// `Some(spans)` 时逐字起止以这里的 `start_ms / end_ms` 为准（每段覆盖的字符区间
    /// 由 [`crate::lyric_view::build_word_spans`] 生成）；此时 [`Self::lit_fraction`] 被忽略。
    /// `None`（默认）= 走旧的整行比例路径；**没有逐字信息时绝不调用 `with_word_spans`**，
    /// 绝不估算逐字时间。
    pub word_spans: Option<Vec<LyricWordSpan>>,
    /// 当前播放位置（毫秒，绝对时间轴）；只在 `word_spans` 有值时被消费。
    pub playhead_ms: f64,
    /// 逐字微动效配置（L5）。`None`（默认）= 关闭，既有渲染完全不变。
    ///
    /// 打开后需要同时有 `word_spans` 才会生效：`text.rs` 按每字的
    /// `eval_glyph_effect` 结果做颜色 / alpha / 字内扫字裁剪调制；逐字微抬、缩放、
    /// 模糊、辉光在 glyphon 排版结构下无法直接施加，由 [`crate::lyric_view::GlyphEffect`]
    /// 返回供上层或后续 shader 使用。
    pub lyric_effect: Option<LyricEffectConfig>,
    /// 字重（P0-C：白色系下唯一还能拉开层级的轴）。
    ///
    /// # 为什么需要它
    ///
    /// 强调色回退白色后，三档层级全靠 alpha。实测（`verify_numbers.py`）：
    /// 已唱 255 / 未唱 211 / 下一行 193 —— 相邻差 44 与 17.6 够分辨，
    /// 但**下一行 3.06:1 正好踩在 WCAG 3.0 门槛上**，而它是 16px 小字。
    ///
    /// alpha 不能再往下调（实测 165/135 方案会把 next 打到 2.78:1，反而跌破），
    /// 颜色已由用户裁决回退 —— 所以只能加字重：
    /// 粗体在低对比下的笔画辨识度显著高于细体。
    ///
    /// apple-design §15 原话：「用字重加存在感，而不是占更多空间」。
    pub weight: Weight,
    /// 右缘渐隐带宽（物理像素；`0.0` = 关闭）。
    ///
    /// 批次 6：横排长句在歌词槽末端不再硬裁 —— 带这个值的文字项会交给
    /// `GpuContext` 的「右缘渐隐层」：先画进整幅离屏纹理，再在合成时按屏幕
    /// x 坐标把 `[rect.right - edge_fade_px, rect.right]` 线性淡到 0。
    /// 整项只有一个颜色、glyphon 又只能整项一个颜色，表达不了「段尾淡出」，
    /// 所以和竖排 `ROTATE_BLIT` 的渐隐一样放在合成阶段逐像素做。
    ///
    /// 只在**横排**（`rotation_deg == 0`）生效：竖排长句的尾端渐隐已有
    /// `Scene::rot_edge_fade_px` 与竖排逐格 `edge_fade_px` 两条路径。
    pub edge_fade_px: f32,
    /// 亚像素位移（物理像素，最终布局坐标系；默认 `(0.0, 0.0)`）。
    ///
    /// 只进入第二趟 `TextArea.left/top`，不改 `rect`、裁剪界或排版缓存：给逐帧
    /// 过渡行做小数位移，glyphon 会按 0.25px 子像素档栅格化，消掉整像素台阶。
    /// 仅直立绘制路径消费；旋转层不使用。
    pub subpixel_offset: (f32, f32),
}

/// 水平对齐。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextAlign {
    /// 左对齐。
    #[default]
    Start,
    /// 居中。
    Center,
    /// 右对齐。
    End,
}

/// 超长处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Overflow {
    /// 裁切（超出部分不画）。
    #[default]
    Clip,
    /// 末尾加省略号（测量 + 二分截断）。
    Ellipsis,
}

impl TextItem {
    /// 建一个左对齐、裁切的文字项。
    pub fn new(text: impl Into<String>, font_px: f32, line_px: f32, color: Rgba8, rect: Rect) -> Self {
        // 擦亮色默认与正文同色：没设 `with_karaoke` 时只是「整行一个颜色」，
        // 不会因为多了一个字段而改变任何既有行为。
        let lit_color = color;
        Self {
            text: text.into(),
            font_px,
            line_px,
            color,
            rect,
            clip_rect: None,
            align: TextAlign::Start,
            align_ratio: None,
            overflow: Overflow::Clip,
            scroll_px: 0.0,
            single_line: false,
            vertical: false,
            rotation_override_deg: None,
            lit_fraction: None,
            lit_color,
            karaoke_soft_em: 0.0,
            word_spans: None,
            playhead_ms: 0.0,
            lyric_effect: None,
            weight: Weight::NORMAL,
            edge_fade_px: 0.0,
            subpixel_offset: (0.0, 0.0),
        }
    }

    /// 设亚像素位移（物理像素）。非有限值记 0，每轴夹到 ±1px。
    pub fn with_subpixel_offset(mut self, x: f32, y: f32) -> Self {
        let clean = |v: f32| if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 };
        self.subpixel_offset = (clean(x), clean(y));
        self
    }

    /// 加粗本项。
    ///
    /// # 为什么暴露语义而不暴露 `Weight`
    ///
    /// 调用方（`meowody-app`）只该回答「这一行要不要更重」，
    /// 不该被迫依赖 `cosmic_text::Weight` 这个渲染层内部类型。
    /// 真要更多档位时再加 `with_weight`，现在只有「当前行 / 下一行」两态。
    pub fn with_emphasis(mut self) -> Self {
        self.weight = Weight::BOLD;
        self
    }

    /// 本项是否被加粗（诊断 / 单测）。
    ///
    /// 让调用方与测试判「粗不粗」时不必依赖 `cosmic_text::Weight` ——
    /// `meowody-app` 并不依赖 `cosmic_text`，暴露裸类型会逼它加依赖。
    pub fn is_emphasized(&self) -> bool {
        self.weight >= Weight::SEMIBOLD
    }

    /// 中等字重（500），用于 hover 时间小字。
    ///
    /// 仍不暴露 `Weight`：调用方只说「要 500 档」。500 < SEMIBOLD，
    /// 所以 `is_emphasized()` 仍为 `false`（不算粗体）。
    pub fn with_medium(mut self) -> Self {
        self.weight = Weight::MEDIUM;
        self
    }

    /// 字重数值（400 / 500 / 700），诊断 / 单测用。
    pub fn weight_value(&self) -> u16 {
        self.weight.0
    }

    /// 逐字擦亮：已唱过的前若干个字用 `lit` 色画。
    ///
    /// `fraction` 会被夹到 `0.0..=1.0`（上游理论上已经夹过，但这一层不能信任它 ——
    /// 一个 `NaN` 传进来会让下面「按字数取整」那步算出垃圾下标）。
    pub fn with_karaoke(mut self, fraction: f32, lit: Rgba8) -> Self {
        // `NaN.clamp()` 返回 NaN，所以要显式兜住：非有限值一律当成「全亮」，
        // 因为「唱到哪算到哪」的失效方向是「整行都亮」，那是不会让人误读的状态。
        let f = if fraction.is_finite() {
            fraction.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.lit_fraction = Some(f);
        self.lit_color = lit;
        self
    }

    /// 启用**软**逐字擦亮：过渡带宽度为 `feather_em` × `font_px`（0.10 = 0.1em）。
    ///
    /// - `0.0` 或非有限值（含 NaN/±inf）⇒ 退回旧行为（rich-text 整字硬切）；
    /// - 其余夹到 `0.0..=1.0`。
    ///
    /// 需要配合 [`Self::with_karaoke`] 使用（`lit_fraction` 为 `Some(progress)` 才绘制擦亮）。
    /// 和 `with_karaoke` 的调用顺序无关。
    pub fn with_karaoke_soft(mut self, feather_em: f32) -> Self {
        self.karaoke_soft_em = sanitize_soft_em(feather_em);
        self
    }

    /// 接入真实词段 / 字形级进度（L5）：每段的字符区间与毫秒起止 + 当前播放位置。
    ///
    /// - `spans` 为空 ⇒ 视作没有逐字信息（`word_spans = None`），保持旧行为；
    /// - 传入后优先于 `lit_fraction`：硬切按真实段起止算每字进度，软擦亮按唱头
    ///   在当前词段内的像素位置推进；`lit_fraction` 路径仍完整保留为兼容回退。
    pub fn with_word_spans(mut self, spans: Vec<LyricWordSpan>, playhead_ms: f64) -> Self {
        self.word_spans = if spans.is_empty() { None } else { Some(spans) };
        self.playhead_ms = playhead_ms;
        self
    }

    /// 是否有真实逐字信息（非空词段表）。
    pub fn has_word_spans(&self) -> bool {
        self.word_spans.as_ref().is_some_and(|spans| !spans.is_empty())
    }

    /// 是否带任何擦亮数据（逐字词段或旧的整行比例）。
    pub fn has_karaoke(&self) -> bool {
        self.has_word_spans() || self.lit_fraction.is_some()
    }

    /// 是否需要逐字符几何（软擦亮或「逐字微动效 + 词段」任意一条启用）。
    pub fn needs_wipe_chars(&self) -> bool {
        soft_feather_bucket(self.karaoke_soft_em) > 0 || (self.has_word_spans() && self.lyric_effect.is_some())
    }

    /// 打开逐字微动效（L5）。默认关闭；只有同时给出 `word_spans` 才会生效。
    ///
    /// 配置里的 `motion / word_glow / unsung_defocus / fill` 等轴详见
    /// [`crate::lyric_view::LyricEffectConfig`]。`Sweep` 预设（默认）不含任何微抬/缩放/
    /// 辉光/失焦，只按真实字形进度做逐字扫字与颜色调制。
    pub fn with_lyric_effect(mut self, effect: LyricEffectConfig) -> Self {
        self.lyric_effect = Some(effect);
        self
    }

    /// 关闭逐字微动效（回到默认的仅擦亮路径）。
    pub fn without_lyric_effect(mut self) -> Self {
        self.lyric_effect = None;
        self
    }

    /// 应用解析后的歌词调色板（自动对比度 / 高对比 / 自定义的解析结果来自
    /// [`crate::lyric_view::resolve_lyric_colors`]）：`color = base`、`lit_color = highlight`。
    pub fn with_lyric_colors(mut self, colors: LyricColors) -> Self {
        self.color = colors.base;
        self.lit_color = colors.highlight;
        self
    }

    /// 自动对比度应用点（L5）：把主题输入直接解析成 `(highlight, base, glow)` 并写进
    /// `lit_color` / `color`。高亮色相对 `input.surface` 至少 4.5:1（高对比模式取
    /// `foreground`）；随后调用 `with_karaoke` 时 `lit_color` 已被高亮色占据。
    pub fn with_resolved_lyric_colors(
        mut self,
        input: &LyricColorInput,
        auto_color: bool,
        high_contrast: bool,
    ) -> Self {
        let colors = crate::lyric_view::resolve_lyric_colors(input, auto_color, None, None, high_contrast);
        self.color = colors.base;
        self.lit_color = colors.highlight;
        self
    }

    /// 设置右缘渐隐带宽（物理像素）。
    ///
    /// 非有限值或 `<= 0` 视为关闭（`0.0`）—— 渐隐带算不出来时宁可整行硬裁，
    /// 也不能把整项乘成 0 让歌词凭空消失。
    pub fn with_edge_fade_px(mut self, px: f32) -> Self {
        self.edge_fade_px = if px.is_finite() && px > 0.0 { px } else { 0.0 };
        self
    }

    /// 按 `lit_fraction` 把文本切成「已唱」与「未唱」两半。
    ///
    /// # 这是**整字**边界，没有「半个字」
    ///
    /// 返回的是「前若干个字全亮」的切点，只给**旧的硬切路径**用（它把两个 span
    /// 的颜色烘进 `glyph.color`）。逐字**软羽化**（正在唱的那个字亮到几成）
    /// 走 [`Self::with_karaoke_soft`]：`layout_one` 改用无色的 `set_text`，
    /// `prepare` 按字符下标算光标、把同一个 buffer 按 1px 一列裁成多个
    /// `TextArea` 逐列传 `default_color`，缓存键不含 progress/颜色。
    /// 旧的整格羽化（`meowody-app::session.rs::feather_cursor`）仍然兼容，互不冲突。
    ///
    /// 返回「未唱部分的起始**字节**偏移」；`0` = 一个字都还没亮，
    /// `text.len()` = 整行全亮。没有逐字信息时返回 `None`。
    ///
    /// # 为什么返回字节偏移而不是字符下标
    ///
    /// `set_rich_text` 的 `spans` 是按 `&str` 切片给的，直接切字符串最省事。
    /// 用 `char_indices` 累加字节偏移，天然能处理多字节字符。
    ///
    /// # 取整方向
    ///
    /// 硬切路径用 `ceil` 而不是 `floor`：唱到 0.5 个字时应当**两个**字都开始变亮
    /// （第一个完全亮、第二个刚亮一点点）。用 `floor` 会让「刚开始唱第一个字」
    /// 时一个字都不亮，观感上像卡住了。软路径不看这个切点（它按
    /// `exact = char_count × progress` 的连续下标推进）。
    pub fn karaoke_split(&self) -> Option<usize> {
        // L5：真实逐字词段优先（按段起止算每字进度；没有逐字信息时绝不走这里）。
        if let Some(spans) = self.word_spans.as_deref().filter(|spans| !spans.is_empty()) {
            let total = self.text.chars().filter(|c| *c != '\n' && *c != '\r').count();
            if total == 0 {
                return None;
            }
            let progress = crate::lyric_view::char_lit_progress_by_count(total, spans, self.playhead_ms);
            // 硬切是整字边界：只要有任意进度 (> 0) 就点亮该字（与旧 ceil 口径一致）。
            // 逐字时间段顺序递增，被点亮的字天然是前缀。
            let lit = progress.iter().take_while(|p| **p > 0.0).count().min(total);
            if lit == 0 {
                return Some(0);
            }
            return Some(logical_char_byte_offset(&self.text, lit));
        }
        let f = self.lit_fraction?;
        let total = self.text.chars().count();
        if total == 0 {
            return None;
        }
        let lit = ((total as f32) * f).ceil() as usize;
        let lit = lit.min(total);
        // 找第 `lit` 个字符的字节偏移
        let byte = self
            .text
            .char_indices()
            .nth(lit)
            .map(|(i, _)| i)
            .unwrap_or(self.text.len());
        Some(byte)
    }

    /// 竖排（字形正立，一字一行，自上而下）。
    pub fn with_vertical(mut self, vertical: bool) -> Self {
        self.vertical = vertical;
        self
    }

    /// 覆盖旋转层的旋转方向（`Some(90)` = 顺时针，`Some(-90)` = 逆时针）。
    ///
    /// `0` 或非 `±90` 的值按「跟随场景旋转」处理（存为 `None`）。
    /// 仅对竖排场景里 `vertical == false` 的项生效；见 [`Self::rotation_override_deg`]。
    pub fn with_rotation_override(mut self, deg: i32) -> Self {
        self.rotation_override_deg = if deg == 90 || deg == -90 { Some(deg) } else { None };
        self
    }

    /// 设置对齐。
    pub fn with_align(mut self, align: TextAlign) -> Self {
        self.align = align;
        self
    }

    /// 设置水平位置比例（0.0 = 左、0.5 = 居中、1.0 = 右）。
    ///
    /// 非有限值不会变成 NaN 把文字推到画布外：`NaN` 按居中（0.5）处理，
    /// `+inf`/`-inf` 分别夹到 1.0/0.0。滚动时（`scroll_px > 0` 且夹取后仍 > 0）
    /// 仍然忽略对齐，从 `rect.x - scroll_px` 开始。
    pub fn with_align_ratio(mut self, ratio: f32) -> Self {
        self.align_ratio = Some(if ratio.is_nan() { 0.5 } else { ratio.clamp(0.0, 1.0) });
        self
    }

    /// 设置超长策略。
    pub fn with_overflow(mut self, overflow: Overflow) -> Self {
        self.overflow = overflow;
        self
    }

    /// 设置滚动偏移（AC-5.5）。
    ///
    /// 传负值按 0 处理；传超过「末端刚好贴齐」的值会被夹住。
    /// 单行排版（不折行），超宽时允许溢出——AC-5.5 的滚动前提。
    pub fn with_single_line(mut self, single_line: bool) -> Self {
        self.single_line = single_line;
        self
    }

    pub fn with_scroll_px(mut self, scroll_px: f32) -> Self {
        self.scroll_px = scroll_px.max(0.0);
        self
    }

    /// 设置可见裁剪窗（与 [`Self::rect`] 不同：`rect` 仍是排版原点）。
    ///
    /// 只改 `glyphon` 的 `TextBounds`，不进排版缓存键 —— 逐帧滚动时窗口可能
    /// 跟着槽位微微变化，不能因此每帧重排。
    pub fn with_clip_rect(mut self, clip: Rect) -> Self {
        self.clip_rect = Some(clip);
        self
    }

    /// 是否是空的（没有可画的字符）。
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty() || self.rect.w <= 0 || self.rect.h <= 0 || self.font_px <= 0.0
    }
}

/// 正文字体族（用户 2026-12-15 裁决：换更圆润的等线）。
///
/// `DengXian`（等线）是 Windows 10/11 自带的 CJK 字体，笔画比雅黑更圆润柔和。
/// **不下载任何 CDN 字体**（AC-NF7.2）。
///
/// # 为什么标点不跟着换
///
/// 等线缺 `U+FE45..FE48` 四个竖排标点码点，且 `U+FE12`（。）的墨迹落在格子
/// 中部偏下而不是雅黑的右上角 —— 正文换等线没问题，但竖排标点必须保雅黑，
/// 否则会出豆腐块或位置错乱。见 [`PUNCT_FAMILY`] 与 [`fallback_families`]。
pub const FONT_FAMILY: &str = "DengXian";

/// 竖排标点专用字体族：雅黑（有全部 `U+FE10..FE4F` 码点且墨迹位置已验证）。
///
/// 只有经过 `meowody_render::vert_form` 换形后的竖排标点（单个字符一个
/// `TextItem`）才走这里；正文汉字、英文、数字都用 [`FONT_FAMILY`]。
pub const PUNCT_FAMILY: &str = "Microsoft YaHei UI";

/// 回退字体族（YaHei 缺失某些假名/符号时兜底）。
///
/// cosmic-text 的 `Attrs` 不直接支持「字体链」，所以这里靠
/// [`fallback_families`] 在排版前显式判断：文本含假名时才追加日文字体。
pub const FALLBACK_FAMILY: &str = "Yu Gothic UI";

/// 这个字符是不是竖排表示形式的标点（`U+FE10..FE4F`）。
///
/// 竖排直立格是一格一个 `TextItem`，含标点的格一定是纯标点 —— 判断干净。
/// 命中就用雅黑（等线缺 `U+FE45..FE48` 且 `U+FE12` 墨迹错位）。
fn is_vertical_punct(c: char) -> bool {
    matches!(c, '\u{FE10}'..='\u{FE4F}')
}

/// 给一段文本选字体族链。
///
/// - 竖排标点（`U+FE10..FE4F`）⇒ 雅黑优先（等线缺码点/墨迹错位）；
/// - 含假名 ⇒ 日文字体优先（假名字形更完整）；
/// - 其余 ⇒ 等线正文。
///
/// AC-L6：UI 语言只有简体中文，所以不按系统语言切换，只按文本内容判断。
pub fn fallback_families(text: &str) -> Vec<&'static str> {
    let has_kana = text
        .chars()
        .any(|c| matches!(c, '\u{3040}'..='\u{309F}' | '\u{30A0}'..='\u{30FF}' | '\u{31F0}'..='\u{31FF}'));
    let has_vert_punct = text.chars().any(is_vertical_punct);
    if has_kana {
        vec![FALLBACK_FAMILY, FONT_FAMILY]
    } else if has_vert_punct {
        vec![PUNCT_FAMILY, FONT_FAMILY]
    } else {
        vec![FONT_FAMILY, FALLBACK_FAMILY]
    }
}

/// 文字绘制层（持有 `cosmic-text` / `glyphon` 的 GPU 资源）。
pub struct TextLayer {
    /// 共享的字体系统。
    ///
    /// # 为什么是 `Rc` 而不是各占一份
    ///
    /// v0.4 把文字拆成直立层与旋转层（见 `gpu::GpuContext::text_upright` 的注释）。
    /// 两层各建一份 `FontSystem` 要**各扫一遍系统字体**（本机实测 387 ms/次，
    /// 见 `fonts.rs` 的模块注释），首帧直接翻倍超预算。改成共享：两种层共用
    /// 同一个字形缓存与字体库，只各自持有自己的 atlas / renderer / 排版缓存。
    ///
    /// 用 `Rc` 而不是 `Arc`：`TextLayer` 全程在渲染线程内使用，不跨线程。
    font_system: std::rc::Rc<std::cell::RefCell<FontSystem>>,
    swash_cache: SwashCache,
    atlas: TextAtlas,
    renderer: TextRenderer,
    viewport: Viewport,
    /// 最终屏幕朝向的目标尺寸（竖排时是 48×360），用于坐标换算。
    width: u32,
    height: u32,
    /// 文字实际渲染到的纹理尺寸（竖排时是横向中间纹理 360×48）。
    render_w: u32,
    render_h: u32,
    /// 单调递增的 LRU 时钟（比 `next_tick()` 读全表便宜，也不会借用冲突）。
    clock: u64,
    /// 每个 `TextItem` 的排版缓存，键是 `(text, font_px 位模式, line_px 位模式, w, align, …)`。
    ///
    /// 行切换很频繁但**内容相同的帧很多**（同一行歌词在 20 Hz 下重复 50 次），
    /// 缓存能把排版次数从「每帧」降到「每行」。
    layout_cache: HashMap<LayoutKey, LayoutEntry>,
    /// 上一次 `prepare` 是否成功（默认 `false`：还没成功准备过任何一帧）。
    ///
    /// # 为什么需要它（真机缺陷：歌词串字，用户 2026-12-19）
    ///
    /// glyphon 的 `TextRenderer::prepare` 先在开头 `glyph_vertices.clear()`，
    /// 再逐字形处理；一旦中途报错（图集满 ⇒ `AtlasFull`）就**提前返回**，
    /// 根本没走到后面那次 `queue.write_buffer` ⇒ 顶点缓冲里还是**上一帧**的
    /// 旧字形，而 `glyph_vertices.len()` 却是「新的一帧算到一半」的数量。
    /// `render` 只按这个 len 去画 ⇒ 屏幕上画出旧帧（甚至别的歌）的字形。
    ///
    /// 所以 `prepare` 失败后这一帧**一律不画**（宁缺毋滥）；成功才画。
    prepared_ok: bool,
    /// 测试注入：让下一次 `prepare` 直接失败一次（模拟图集满的 `AtlasFull`）。
    ///
    /// 真实的 `AtlasFull` 需要把 8192² 的图集填满才复现，单测里不现实；这里给一个
    /// 同形状的失败入口：`prepare` 在动 `glyph_vertices` 之前就返回 Err ——
    /// 此时顶点缓冲和 `glyph_vertices.len()` 还是上一帧的完整一份，正是原缺陷
    /// 最坏的情形（整份旧字形被原样画出来）。
    /// 回归测试见 `gpu::tests::failed_text_prepare_does_not_draw_previous_frames_glyphs`。
    #[cfg(test)]
    pub(crate) fail_next_prepare: bool,
}

/// 排版缓存键。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LayoutKey {
    text: String,
    /// 字号（`f32` 的原始位模式）。
    ///
    /// # 为什么不能像以前那样 `as u32` 截断（真机缺陷，用户 2026-12-19
    /// 「歌词变过来的时候不流畅」）
    ///
    /// 行切换的整列位移动画会让新当前行的字号在 `next_px → cur_px` 之间**连续**
    /// 插值（如 18 → 19.35 → 19.7 → 19.9 → 20）。旧键把字号截成整数桶：同桶
    /// 第一帧排出的字形（19.35px）会被后面 19.7 / 19.9 / 19.98 的帧原样复用，
    /// 直到过渡结束、字号落到整 20 才换桶重排。GPU 探针实测结算帧（旧字体
    /// 19.35px → 稳态 20px）：墨迹面积 +12.8%、行宽 +3px、字顶跳 1px ——
    /// 肉眼看就是「过渡全程没变大，最后咯噔一下才变大」。
    ///
    /// 字号是 shaping 的连续输入，不同字号必须各排各的。一次过渡每行只有
    /// 7 帧、每帧至多 2–3 个文字项（≤ 20 条新键），128 条 LRU 从容装下；
    /// 稳态停在整数号上，仍然只占一条。
    font_px_bits: u32,
    /// 行高（`f32` 原始位模式）；进键理由同 [`LayoutKey::font_px_bits`]。
    line_px_bits: u32,
    max_w: i32,
    align: u8,
    /// 单行排版标志必须进缓存键，否则「同一句话排一次折行版、再排一次单行版」
    /// 会互相命中对方的缓存，滚动与省略号都会错乱。
    single_line: bool,
    /// 竖排标志同理：竖排与横排是两种完全不同的排版结果。
    vertical: bool,
    /// 软擦亮的羽化带宽度桶（`0` = 旧的硬切/无擦亮；`> 0` = 软擦亮，单位 1/1000 em）。
    ///
    /// 软路径用 `set_text` 排版（`glyph.color` 全是 `None`），颜色逐帧由
    /// `default_color` 传入 ⇒ 键里**不能**出现 progress 或颜色，否则每帧重排；
    /// 但必须与硬路径分开（硬路径把颜色烘进了 buffer，共用会画错颜色）。
    /// 羽化宽度本身不影响字形位置，进键只是按需求区分软模式与不同过渡带；
    /// 量化到 0.001em 避免同一个风格的浮点尾数造出两条缓存。
    soft_feather: u16,
    /// L5：排版时是否必须建立逐字符几何（`wipe_chars`）。
    ///
    /// `true` = 软擦亮或「逐字微动效 + 词段」；这类条目的 Buffer 用无色 `set_text`
    /// 排版（`glyph.color` 全空），颜色逐帧由 `default_color` 传入。`false` = 旧的
    /// 硬切/普通路径。进键避免「先排了无色 buffer」与「带颜色烘焙的 buffer」互串。
    needs_wipe: bool,
    /// 逐字擦亮的切点（`karaoke_split()` 给的**字节偏移**，无擦亮时 0）。
    ///
    /// # 为什么必须在键里（真机缺陷，用户 2026-12-11「逐字擦亮没整好」）
    ///
    /// 排版结果把颜色烘进了 `glyph.color`（`set_rich_text` 的双 span），
    /// 键里没有切点 ⇒ 同一行歌词从换行那一帧起**永远命中旧颜色** ——
    /// 真机连拍取证：理论进度 0.171→0.673 一路涨，截图上已唱像素恒 8176。
    /// 单测抓不到是因为 `karaoke.rs` 每条测试都新建 GPU 只渲一帧，
    /// 缓存永远是空的（回归测试见 `tests/karaoke_frames.rs`）。
    ///
    /// # 为什么放「切点」而不是 f32 比例
    ///
    /// `karaoke_split` 已经 ceil 到整字符，切点在同一个字符内多帧不变 ⇒
    /// 键不变 ⇒ 仍然命中缓存。一行 20 字最多 21 条，排版频率从 20 Hz
    /// 降到「每跨一个字符一次」（约 2–5 Hz），既修了冻结又没退化成每帧重排。
    /// 直接把 f32 塞进键（`Eq`/`Hash` 还得先量化）会让每帧都重排 —— 没必要。
    lit_split: usize,
    /// 烘进 `glyph.color` 的那两个颜色（打包成一个 u64）。
    ///
    /// **只在有擦亮时非零**：`set_rich_text` 会把两个 span 的颜色都写进
    /// `glyph.color`，于是它们同样被缓存冻住；而 `set_text` 那条路
    /// `glyph.color` 是 `None`，颜色走每帧都传的 `default_color`，本来就该
    /// 保持键不变（否则会把所有无擦亮的文字项白白多算一份键）。
    /// 加它不为别的，只为「运行时换主题色」不会让旧颜色残在缓存里。
    lit_colors: u64,
    /// 字重（`Weight` 的原始 u16）。
    ///
    /// # 为什么必须在键里 —— 我这次犯的和 `lit_split` 完全同一个错
    ///
    /// `Weight` 影响 `Attrs`，进而影响**排版结果本身**（字形是粗体的那份）。
    /// 不进键的话，同一段文字「先以常规体排一次、再以粗体排一次」会命中
    /// 彼此：屏幕上粗体行显示成常规体，或反过来。
    ///
    /// 上面 `lit_split` 的注释已经把这条道理写得很清楚了
    /// （颜色烘进 glyph 就必须进键），我加 weight 时**没想到同一条规则也适用**
    /// —— 证伪时发现：把 `attrs_for` 的 weight 改成常量 NORMAL，
    /// render 层 110 条测试全绿，因为没有任何一条用例排两遍不同字重的同样文字。
    /// 补了 `different_weights_do_not_share_a_layout_cache_entry` 才钉住。
    weight_key: u16,
}

/// 缓存条目。
struct LayoutEntry {
    /// 排版结果。横排恒 1 个；竖排时也是一个（v0.3 起强制单列）。
    buffers: Vec<Buffer>,
    /// 实际排版宽度（可能小于 `max_w`，用于对齐）。
    measured_w: f32,
    /// 竖排时的**总高**（所有字沿滚动轴堆起来的高度）；横排恒 0。
    ///
    /// # 为什么不复用 `measured_w`
    ///
    /// 竖排的滚动轴是 y 轴，与 `measured_w`（x 轴宽度）不是一回事。曾经想过
    /// 让 `measured_w` 在竖排时改存总高，但那会让 `PreparedArea::left()` 的
    /// 对齐算式（拿 `measured_w` 和 `rect.w` 求余量）在竖排下算出无意义的数。
    /// 两个语义就两个字段，别偷。
    measured_h: f32,
    /// 竖排时的列宽（横排恒为 0）。
    column_w: f32,
    /// 这一条是不是竖排排版的结果（决定滚动轴是 y 还是 x）。
    vertical: bool,
    /// 软擦亮的逐字符几何（沿排字方向的起点与长度，排版坐标系）。
    ///
    /// 只有软模式（`soft_feather > 0`）才会填；硬路径/普通文字留空。
    /// 索引就是**字符下标**（换行符不算，见 [`build_wipe_chars`]），
    /// 缓存命中时逐帧复用，不随 progress 变化。
    wipe_chars: Vec<WipeChar>,
    /// 最后使用时刻（用于 LRU 淘汰）。
    last_used: u64,
}

/// 排版缓存上限。一行歌词最多几十个字符，128 条足够覆盖「当前行 + 下一行 + 翻译」。
const LAYOUT_CACHE_CAPACITY: usize = 128;

impl TextLayer {
    /// 建一个文字层。
    ///
    /// `format` 必须与渲染目标一致（`Bgra8Unorm`）。
    pub fn new(device: &Device, queue: &Queue, format: TextureFormat) -> Self {
        Self::new_with_fonts(
            device,
            queue,
            format,
            std::rc::Rc::new(std::cell::RefCell::new(FontSystem::new())),
        )
    }

    /// 用一个**已经建好**的字体系统来建文字层。
    ///
    /// # 为什么需要这个入口（AC-NF4.3）
    ///
    /// `FontSystem::new()` 会 `load_system_fonts()` 扫描并解析全部系统字体，
    /// 官方文档自己写着「release 构建下最长可达一秒」。它在 `GpuContext::new()`
    /// 里同步执行，就会整段压到首帧时间上——本机实测首帧 **487 ms**，
    /// 超 AC-NF4.3 的 400 ms 预算，且超支的 387 ms 全在这一句话上。
    ///
    /// 让调用方先在后台线程把字体系统建好，主线程拿到后从这里注入，
    /// 首帧就不必等字体扫描。
    pub fn new_with_fonts(
        device: &Device,
        queue: &Queue,
        format: TextureFormat,
        font_system: std::rc::Rc<std::cell::RefCell<FontSystem>>,
    ) -> Self {
        let cache = Cache::new(device);
        // `TextRenderer::new` 要 `&mut TextAtlas`，但它只从中取/建 pipeline，
        // **不持有引用**（`TextRenderer` 的字段里没有 atlas）。所以先建 atlas、
        // 可变借一次喂给 renderer，再把它移进 struct —— 借用结束于语句末尾。
        let mut atlas = TextAtlas::new(device, queue, &cache, format);
        let renderer = TextRenderer::new(&mut atlas, device, MultisampleState::default(), None);
        let viewport = Viewport::new(device, &cache);
        Self {
            font_system,
            swash_cache: SwashCache::new(),
            atlas,
            renderer,
            viewport,
            width: 0,
            height: 0,
            render_w: 0,
            render_h: 0,
            clock: 0,
            layout_cache: HashMap::new(),
            prepared_ok: false,
            #[cfg(test)]
            fail_next_prepare: false,
        }
    }

    /// 更新尺寸。
    ///
    /// `dst_w`/`dst_h` 是**最终屏幕朝向**的目标尺寸（竖排时是 48×360），
    /// 用于 [`unrotate_rect`] 的坐标换算。
    ///
    /// `render_w`/`render_h` 是**这一帧文字实际画到的纹理**尺寸：
    /// - 横排 = 目标本身（48×360 或 360×48）；
    /// - 竖排 = 横向中间纹理（360×48）。
    ///
    /// 两者在竖排时**宽高互换**，必须分开传 —— 第一版把 viewport 也设成目标尺寸，
    /// 结果 glyphon 按 48×360 的 NDC 往 360×48 的纹理上画，文字全部被裁掉
    /// （实测：旋转后画面完全空白）。
    pub fn resize(&mut self, queue: &Queue, dst_w: u32, dst_h: u32, render_w: u32, render_h: u32) {
        let changed =
            self.width != dst_w || self.height != dst_h || self.render_w != render_w || self.render_h != render_h;
        if !changed {
            return;
        }
        self.width = dst_w;
        self.height = dst_h;
        self.render_w = render_w;
        self.render_h = render_h;
        self.viewport.update(
            queue,
            Resolution {
                width: render_w.max(1),
                height: render_h.max(1),
            },
        );
        // 尺寸变了，排版宽度可能也变了 ⇒ 缓存全部失效
        self.layout_cache.clear();
    }

    /// 准备一帧的文字（在 `begin_render_pass` **之前**调用）。
    ///
    /// `rotation_deg`：0 = 横排；90/-90 = 竖排。
    ///
    /// # 竖排怎么处理
    ///
    /// `text_items` 里的矩形是**屏幕朝向**坐标（`compute_layout` 的输出）。
    /// 竖排时 host 是 48 宽 × 360 高，直接在窄条里排版会让 cosmic-text 逐字折行
    /// （实测：「作词：胡如虹」被拆成一列竖字，完全不可读）。
    ///
    /// 因此竖排时本模块把每个矩形的 (x, y, w, h) **逆旋转**成横向坐标系
    /// （w/h 互换、坐标换轴），在横向空间里正常排版 → 渲染到中间纹理 →
    /// 由 `GpuContext` 用 `ROTATE_BLIT` 整体旋转 90° 贴回。
    ///
    /// 这个「逆旋转」必须与 `ROTATE_BLIT` 的公式严格互逆，否则文字会错位。
    pub fn prepare(
        &mut self,
        device: &Device,
        queue: &Queue,
        text_items: &[&TextItem],
        rotation_deg: i32,
    ) -> Result<(), String> {
        // 先假定失败：后面任何提前返回都会让 `render` 本帧什么都不画
        // （见 `prepared_ok` 的注释）。
        self.prepared_ok = false;
        #[cfg(test)]
        if std::mem::take(&mut self.fail_next_prepare) {
            return Err("测试注入：模拟 glyphon 图集满（AtlasFull）".to_string());
        }
        // 第一趟：确保每一项的排版都在缓存里（这一趟要 `&mut self`）。
        //
        // 借用约束决定了必须分两趟：第二趟要把 `&e.buffer` 借出来拼 `TextArea`，
        // 而拼 `TextArea` 期间不能再改 `layout_cache`（否则就是可变/不可变借用冲突）。
        // 每一项带上「夹好的滚动偏移」：`(key, layout_rect, align, color, scroll_px)`。
        // 参数是 `&[&TextItem]` 而不是 `&[TextItem]`：v0.4 起竖排要把文字拆成
        // 「直立层」与「旋转层」两套分别 prepare（见 `gpu::GpuContext` 的
        // `text_upright` / 旋转方向层），按是否进旋转层过滤。传引用切片可以在
        // 不过滤时零拷贝，也避免每帧 clone 一遍歌词字符串。
        let mut keys: Vec<PendingArea> = Vec::with_capacity(text_items.len());
        for &item in text_items.iter() {
            if item.is_empty() {
                continue;
            }
            // 竖排的项：**不换轴**，直接在最终坐标系里按竖向排版。
            //
            // 这里曾经无条件 `unrotate_rect`：那是「整幅旋转」方案的算法，
            // 配的是「把横排结果转 90° 贴回」。整幅旋转不改字形朝向，
            // 转完每个字都是躺着的（真机截图里人要歪头读），所以竖排改成
            // 真正的竖向排版之后，矩形也不能再换轴了——否则排出来的
            // 「一字一行」会被当成横向坐标去画，位置全错。
            let layout_rect = if rotation_deg == 0 || item.vertical {
                item.rect
            } else {
                unrotate_rect(item.rect, rotation_deg, self.width, self.height)
            };
            // 可见裁剪窗与排版矩形走同一套换轴（只有旋转层的横排项才需要换轴；
            // 真竖排与横排都在最终坐标系）。`clip_rect` 只进 `TextBounds`，
            // **不进排版键**：它逐帧可能变化，进键就会每帧重排。
            let clip_rect = item.clip_rect.map(|c| {
                if rotation_deg == 0 || item.vertical {
                    c
                } else {
                    unrotate_rect(c, rotation_deg, self.width, self.height)
                }
            });
            // 排版键里必须带旋转后的宽度，否则横竖排会命中同一条缓存。
            // 硬擦亮的切点与颜色烘在 `glyph.color` 里，不进键就会被冻住
            // （真机缺陷，见 `LayoutKey::lit_split` 的注释）；软擦亮则相反：
            // 它用纯 `set_text` 排版（`glyph.color` 全空），只进 `soft_feather`
            // 模式位，**不把 progress / 颜色放进键**，否则每帧都要重排。
            let soft_bucket = soft_feather_bucket(item.karaoke_soft_em);
            let soft = soft_bucket > 0;
            let key = LayoutKey {
                text: item.text.clone(),
                // 必须保留完整 f32：`as u32` 的桶会把过渡中间字号冻在桶内首帧
                // （真机缺陷，见 `LayoutKey::font_px_bits` 的注释）。
                font_px_bits: item.font_px.max(1.0).to_bits(),
                line_px_bits: item.line_px.max(1.0).to_bits(),
                max_w: layout_rect.w,
                align: match item.align {
                    TextAlign::Start => 0,
                    TextAlign::Center => 1,
                    TextAlign::End => 2,
                },
                single_line: item.single_line,
                vertical: item.vertical,
                soft_feather: soft_bucket,
                // L5：逐字微动效需要逐字符几何（即使没用软擦亮）；进键避免命中
                // 没有 wipe_chars 的旧缓存条目。
                needs_wipe: item.needs_wipe_chars(),
                lit_split: if soft { 0 } else { item.karaoke_split().unwrap_or(0) },
                lit_colors: if !soft && item.has_karaoke() {
                    pack_colors(item.color, item.lit_color)
                } else {
                    0
                },
                weight_key: item.weight.0,
            };
            if !self.layout_cache.contains_key(&key) {
                if self.layout_cache.len() >= LAYOUT_CACHE_CAPACITY {
                    self.evict_lru();
                }
                // 排版必须用**换轴后的**矩形，否则文字仍会在 48px 窄条里逐字折行。
                let entry = self.layout_one(item, layout_rect);
                self.layout_cache.insert(key.clone(), entry);
            }
            // LRU 时间戳在第一趟就写好：这样第二趟只需只读借用，不会有借用冲突。
            self.clock = self.clock.wrapping_add(1);
            let now = self.clock;
            if let Some(e) = self.layout_cache.get_mut(&key) {
                e.last_used = now;
            }
            // 滚动偏移在**第二趟之前**夹好：需要 `measured_w`，而只有第一趟
            // 跑完排版缓存里才有它。`Ellipsis` 不滚（文本已截到放得下）。
            keys.push(PendingArea {
                key,
                rect: layout_rect,
                clip_rect,
                align: item.align,
                align_ratio: item.align_ratio,
                color: item.color,
                scroll_px: item.scroll_px,
                lit_color: item.lit_color,
                lit_fraction: item.lit_fraction,
                word_spans: item.word_spans.clone(),
                playback_ms: item.playhead_ms,
                lyric_effect: item.lyric_effect,
                has_karaoke: item.has_karaoke(),
                font_px: item.font_px,
                soft_em: sanitize_soft_em(item.karaoke_soft_em),
                subpixel: item.subpixel_offset,
            });
        }
        // 没有任何文字项时**不能直接 return**。
        //
        // glyphon 的 `prepare` 是在它自己开头 `glyph_vertices.clear()` 的，而我们
        // 提前返回就绕过了这次清空 —— 上一帧准备好的字形顶点还留在 `renderer` 里，
        // 接下来的 `render()` 会把它们**再画一遍**。
        //
        // 真机表现：设置里关掉「显示歌词」后 `lyrics_bundle` 确实清空了（诊断报
        // 「歌词：有结果=false，行数=0」），屏幕上的歌词却一动不动。空迭代器
        // 调一次 `prepare` 就等于把顶点清空，代价是一次空循环。

        // 第二趟：只读地拼 `TextArea`（`last_used` 已在第一趟写好）。
        //
        // 竖排的项在 v0.3 起恒为**单列**（见 `layout_vertical`）：一句只占一列，
        // 不再横向展开。`step` 因此恒 0，保留乘法只是为了让「万一日后多列」的
        // 代码路径仍然正确，不必再改一次。
        let mut areas: Vec<PreparedArea> = Vec::with_capacity(keys.len());
        for p in keys.iter() {
            let Some(e) = self.layout_cache.get(&p.key) else {
                continue;
            };
            // 滚动夹取上限：**竖排沿 y 轴、横排沿 x 轴**，用的是两条不同的内容长度。
            //
            // # 为什么竖排必须用 `rect.h` 而不是 `rect.w`
            //
            // 竖排时 `rect` 是屏幕朝向的矩形，主轴（排字方向）是 h、交叉轴（带宽）是 w。
            // 滚动方向也沿主轴 ⇒ 可见窗口长度是 `rect.h`。
            // 用 `rect.w`（26 Px 的带宽）去夹「十几个字堆成的一百多像素」，
            // `max_scroll` 会算得过大，末尾几屏的字会滑出矩形变成空白——
            // 这正是 v0.3 之前「竖排不能滚」的直觉来源之一，其实是夹错了轴。
            let max_scroll = if e.vertical {
                (e.measured_h - p.rect.h as f32).max(0.0)
            } else {
                (e.measured_w - p.rect.w as f32).max(0.0)
            };
            let scroll_px = p.scroll_px.clamp(0.0, max_scroll);
            let step = if e.column_w > 0.0 { e.column_w } else { 0.0 };
            // 有没有真实词段（L5）：空 Vec 视作无逐字信息。
            let has_word_spans = p.word_spans.as_ref().is_some_and(|spans| !spans.is_empty());
            // 软擦亮只在「真的带擦亮数据」时生效（`lit_fraction` 或真实词段）。
            let soft = p.soft_em > 0.0 && p.has_karaoke;
            for (i, buffer) in e.buffers.iter().enumerate() {
                let base = PreparedArea {
                    buffer,
                    measured_w: e.measured_w,
                    item_rect: p.rect,
                    clip_rect: p.clip_rect,
                    align: p.align,
                    align_ratio: p.align_ratio,
                    color: p.color,
                    scroll_px,
                    // 只有竖排才让 `top()` 消费滚动偏移，横排让它归零后走 `left()`。
                    vertical: e.vertical,
                    // 第 i 列整体右移 i*列宽（竖排单列时恒 0）。
                    column_offset: step * i as f32,
                    // 竖排项不参与整幅旋转（它已经在最终坐标系里排好了）。
                    rotation_deg: if p.key.vertical { 0 } else { rotation_deg },
                    // 整项可见范围（与旧路径完全相同的裁剪界）。
                    clip_flow: None,
                    subpixel: p.subpixel,
                };
                // ---- L5：逐字微动效路径 ----
                //
                // 只在「有真实词段 + 打开 lyric_effect」时启用（默认关闭 ⇒ 既有
                // 测试与渲染完全不变）。glyphon 不能逐字缩放/位移/模糊/发光，所以
                // 这里只消费 `eval_glyph_effect` 的颜色、alpha 与字内扫字范围：
                // 每个逻辑字符按真实进度算两层（基础层 + 高亮层），用 `clip_flow`
                // 把同一个 buffer 沿流动轴切成逐字条带。微抬 `lift_px` / 缩放 `scale` /
                // 失焦 `blur_px` / 辉光由纯函数返回，留给上层或未来 shader。
                if has_word_spans
                    && !e.wipe_chars.is_empty()
                    && let (Some(spans), Some(effect_cfg)) = (p.word_spans.as_deref(), p.lyric_effect)
                {
                    let wipe = &e.wipe_chars;
                    let glyphs: Vec<GlyphPos> = wipe
                        .iter()
                        .enumerate()
                        .map(|(ci, w)| GlyphPos::new(ci, w.start, w.len))
                        .collect();
                    let width = wipe.iter().map(|w| w.end()).fold(0.0f32, f32::max);
                    let origin = if e.vertical { base.top() } else { base.left() };
                    let bounds = rotated_bounds(
                        base.clip_rect.unwrap_or(base.item_rect),
                        base.rotation_deg,
                        self.width,
                        self.height,
                    );
                    let (flow_lo, flow_hi) = if e.vertical {
                        (bounds.1, bounds.3)
                    } else {
                        (bounds.0, bounds.2)
                    };
                    if width > 0.0 && flow_hi > flow_lo {
                        let params = GlyphEffectParams::for_item(effect_cfg, p.lit_color, p.color);
                        for (ci, w) in wipe.iter().enumerate() {
                            let (glyph_p, word_p) =
                                crate::lyric_view::eval_glyph_progress(width, &glyphs, ci, spans, p.playback_ms);
                            let eff = crate::lyric_view::eval_glyph_effect(glyph_p, word_p, &params);
                            let char_lo = origin + w.start;
                            let char_hi = origin + w.end();
                            let lo = (char_lo.floor() as i32).max(flow_lo);
                            let hi = (char_hi.ceil() as i32).min(flow_hi);
                            if hi <= lo {
                                continue;
                            }
                            // 基础层（未唱）：在亮点之前/整段 WordFade 的底色层。
                            if eff.draw_base {
                                areas.push(PreparedArea {
                                    color: eff.base_color,
                                    clip_flow: Some((lo, hi)),
                                    ..base
                                });
                            }
                            if !eff.draw_highlight {
                                continue;
                            }
                            match effect_cfg.fill {
                                LyricFillStyle::WordFade => {
                                    // 单层混色：整字一个颜色，不裁剪。
                                    areas.push(PreparedArea {
                                        color: eff.highlight_color,
                                        clip_flow: Some((lo, hi)),
                                        ..base
                                    });
                                }
                                LyricFillStyle::SharpSweep => {
                                    let sweep_hi = if eff.progress >= 0.999 {
                                        hi
                                    } else {
                                        ((char_lo + w.len * eff.progress).ceil() as i32).clamp(lo, hi)
                                    };
                                    if sweep_hi > lo {
                                        areas.push(PreparedArea {
                                            color: eff.highlight_color,
                                            clip_flow: Some((lo, sweep_hi)),
                                            ..base
                                        });
                                    }
                                }
                                LyricFillStyle::SoftFeather => {
                                    if eff.progress >= 0.999 {
                                        areas.push(PreparedArea {
                                            color: eff.highlight_color,
                                            clip_flow: Some((lo, hi)),
                                            ..base
                                        });
                                    } else {
                                        let band = (w.len * eff.sweep_feather.max(0.0)).max(1.0);
                                        let cursor = char_lo + w.len * eff.progress;
                                        let rest = eff.highlight_color.with_alpha(0);
                                        for (slo, shi, sc) in
                                            wipe_segments(lo, hi, cursor, band, eff.highlight_color, rest)
                                        {
                                            if sc.a > 0 {
                                                areas.push(PreparedArea {
                                                    color: sc,
                                                    clip_flow: Some((slo, shi)),
                                                    ..base
                                                });
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }
                if !soft {
                    areas.push(base);
                    continue;
                }
                // 软擦亮的流动轴范围也必须按**可见窗口**算：顶部被裁掉的那一格
                // 若用完整排版矩形当界，就会把已经滚出槽外的像素也算进渐变区间。
                let bounds = rotated_bounds(
                    base.clip_rect.unwrap_or(base.item_rect),
                    base.rotation_deg,
                    self.width,
                    self.height,
                );
                // 流动轴：横排（含旋转层）沿 x，真竖排沿 y。`bounds` 的这两个分量
                // 已经是「布局坐标系里的整数设备像素列/行」。
                let (flow_lo, flow_hi) = if e.vertical {
                    (bounds.1, bounds.3)
                } else {
                    (bounds.0, bounds.2)
                };
                // 光标在 TextArea 坐标系里的位置：排版原点 + 缓冲内的字形偏移。
                // 对齐与滚动已经由 `left()` / `top()` 吃进去了，所以软擦亮的
                // 分列自然与既有布局同源。
                let origin = if e.vertical { base.top() } else { base.left() };
                // ---- L5：真实词段 / 字形级进度优先 ----
                //
                // `word_playhead_x` 用真实段起止与逐字符几何算唱头位置：某段唱到
                // 一半时唱头落在该段的像素区间内；段与段之间的空档停在已唱完段末端。
                let spans_for_wipe = p.word_spans.as_deref().filter(|spans| !spans.is_empty());
                let word_cursor = spans_for_wipe.and_then(|spans| {
                    let ranges: Vec<(f32, f32)> = e.wipe_chars.iter().map(|w| (w.start, w.end())).collect();
                    crate::lyric_view::word_playhead_x(&ranges, spans, p.playback_ms).map(|c| origin + c)
                });
                let (cursor, progress) = match word_cursor {
                    Some(c) => {
                        let first_start = e.wipe_chars.first().map_or(0.0, |w| w.start);
                        let last_end = e.wipe_chars.iter().map(|w| w.end()).fold(0.0f32, f32::max);
                        // 这里只用端点状态决定「整行未唱 / 整行已唱」；中间态一律走
                        // `wipe_segments` 用真实唱头坐标。
                        let state = if last_end > first_start && c >= origin + last_end {
                            1.0
                        } else if c <= origin + first_start {
                            0.0
                        } else {
                            0.5
                        };
                        (c, state)
                    }
                    None => {
                        // 无逐字信息：旧的整行 `lit_fraction` 比例路径原样保留。
                        let progress = sanitize_progress(p.lit_fraction.unwrap_or(0.0));
                        if progress <= 0.0 {
                            areas.push(PreparedArea { color: p.color, ..base });
                            continue;
                        }
                        if progress >= 1.0 {
                            areas.push(PreparedArea {
                                color: p.lit_color,
                                ..base
                            });
                            continue;
                        }
                        let Some(cursor_layout) = soft_cursor(&e.wipe_chars, progress) else {
                            areas.push(PreparedArea { color: p.color, ..base });
                            continue;
                        };
                        (origin + cursor_layout, progress)
                    }
                };
                // 两端：整项一个颜色，**不留残余的半透明边**（哪怕光标就在端点）。
                if progress <= 0.0 {
                    areas.push(PreparedArea { color: p.color, ..base });
                    continue;
                }
                if progress >= 1.0 {
                    areas.push(PreparedArea {
                        color: p.lit_color,
                        ..base
                    });
                    continue;
                }
                if flow_hi <= flow_lo {
                    continue;
                }
                let band = (p.font_px * p.soft_em).max(1.0);
                for (lo, hi, color) in wipe_segments(flow_lo, flow_hi, cursor, band, p.lit_color, p.color) {
                    areas.push(PreparedArea {
                        color,
                        clip_flow: Some((lo, hi)),
                        ..base
                    });
                }
            }
        }

        // 拼 `TextArea`。
        //
        // # 横排与竖排的区别只在**坐标系**，不在字形
        //
        // -- 横排（rotation == 0）：直接把屏幕朝向的矩形当排版矩形。
        // -- 竖排（rotation == ±90）：矩形已在第一趟被 `unrotate_rect` 换成
        //    横向坐标系的矩形（w/h 互换），排版在**中间纹理** (H, W) 里进行；
        //    字形本身仍是正的，整体旋转由 `GpuContext::blit_rotated_text` 完成。
        //
        // 这样避免了「在 48px 窄条里逐字折行」—— 实测那样会把
        // 「作词：胡如虹」排成一列竖字，完全不可读。
        let glyphon_areas: Vec<TextArea<'_>> = areas
            .iter()
            .filter_map(|a| {
                // 裁剪界用 `clip_rect`（若给了）；排版原点 `left()/top()` 仍按 `item_rect`。
                let bounds = rotated_bounds(
                    a.clip_rect.unwrap_or(a.item_rect),
                    a.rotation_deg,
                    self.width,
                    self.height,
                );
                let (bl, bt, br, bb) = clip_flow_bounds(bounds, a.vertical, a.clip_flow)?;
                Some(TextArea {
                    buffer: a.buffer,
                    left: a.left(),
                    top: a.top(),
                    scale: 1.0,
                    bounds: TextBounds {
                        left: bl,
                        top: bt,
                        right: br,
                        bottom: bb,
                    },
                    default_color: to_color(a.color),
                    custom_glyphs: &[],
                })
            })
            .collect();

        let result = self
            .renderer
            .prepare(
                device,
                queue,
                &mut self.font_system.borrow_mut(),
                &mut self.atlas,
                &self.viewport,
                glyphon_areas,
                &mut self.swash_cache,
            )
            .map_err(|e| format!("glyphon prepare: {e:?}"));
        // **每帧都必须 trim**。glyphon 把「本帧用到的字形」记在 atlas 的
        // `glyphs_in_use` 里，只有 `trim()` 会清空它（`InnerAtlas::trim` 就是
        // `glyphs_in_use.clear()`）。不清的话这些字形**永远不可回收**：
        // `try_allocate` 淘汰 LRU 时碰到 in_use 就直接放弃并返回 None ⇒ 图集只能
        // 一路翻倍（256→512→…→max_texture_dimension_2d=8192），填满后每次
        // `prepare` 都以 `AtlasFull` 失败。
        //
        // 真机后果（用户 2026-12-19「随机显示以前歌词的几个字」）：进程跑 ~30 分钟
        // 后图集满 → `prepare` 每帧失败 → 顶点缓冲停在旧帧 → 屏上一直画旧帧字形
        // （截图里「就可以」来自三首前的歌）。换行过渡还会逐帧插值字号，每帧都
        // 造出一批新字形 key，图集涨得比纯静态文字快得多，于是「跑一阵才犯」。
        //
        // 失败时也要 trim：这一帧已经插进 in_use 的字形同样不该被钉死。
        self.atlas.trim();
        self.prepared_ok = result.is_ok();
        result
    }

    /// 在 `RenderPass` 里画（`prepare` 之后调用）。
    ///
    /// 只有本帧 `prepare` 成功才画：失败时 glyphon 的顶点缓冲还是旧帧的，
    /// 按新的（半截）`glyph_vertices.len()` 去画会画出一堆旧字形（见 `prepared_ok`）。
    pub fn render(&self, pass: &mut wgpu::RenderPass<'_>) -> Result<(), String> {
        if !self.prepared_ok {
            return Ok(());
        }
        self.renderer
            .render(&self.atlas, &self.viewport, pass)
            .map_err(|e| format!("glyphon render: {e:?}"))
    }

    /// 排版一项，返回缓存条目。
    fn layout_one(&mut self, item: &TextItem, rect: Rect) -> LayoutEntry {
        if item.vertical {
            return self.layout_vertical(item, rect);
        }
        let metrics = Metrics::new(item.font_px, item.line_px);
        let mut buffer = Buffer::new(&mut self.font_system.borrow_mut(), metrics);
        let max_w = rect.w.max(1) as f32;
        if item.single_line {
            // 单行：不折行，宽度不限（由调用方用 `max_scroll` 夹住可见范围）。
            //
            // `set_wrap(Wrap::None)` 是 cosmic-text 公开的折行策略开关；
            // 不设的话 `set_size` 的宽度会触发自动折行，`measured_w` 被夹到
            // `max_w` 以内，「超宽多少」就永远测不出来了（AC-5.5 的滚动因此失效）。
            buffer.set_size(None, Some(rect.h.max(1) as f32));
            buffer.set_wrap(cosmic_text::Wrap::None);
        } else {
            buffer.set_size(Some(max_w), Some(rect.h.max(1) as f32));
        }

        // 超长策略：Ellipsis 需要自己截断（需求 §8.5：
        // 「省略号需要自己按行截断（测量 + 二分），不要用 cosmic-text 的 LayoutRun 内部结构」）。
        let text = match item.overflow {
            Overflow::Clip => item.text.clone(),
            Overflow::Ellipsis => self.truncate_with_ellipsis(&mut buffer, item, max_w),
        };

        // ---- 逐字擦亮（§3.6.5）----
        //
        // 用 `set_rich_text` 把一行切成两个 span：已唱（`lit_color`）+ 未唱
        // （`color`）。cosmic-text 会把每个 span 的颜色写进 `glyph.color`，
        // glyphon 的 `prepare` 里 `glyph.color.unwrap_or(default_color)` 正好用它 ——
        // **不需要改着色器，也不需要两个 TextArea**。
        //
        // # 为什么切点用「字数比例」而不是「按字宽」
        //
        // 上游 `Lyrics::word_progress` 是按字数加权的（YRC 一段可覆盖多字符），
        // 两边口径必须一致。按字宽算会让英文歌词的亮起位置与歌声错开。
        //
        // # 擦亮**会**影响缓存键（真机缺陷，用户 2026-12-11）
        //
        // 颜色是 `set_rich_text` 的两个 span **烘进 `glyph.color`** 的，所以排版结果
        // 带着颜色。第一版以为「颜色不改字形位置 ⇒ 缓存只存全亮那一版、在 `prepare`
        // 里按当帧覆盖」—— 那个方案**从未实现**（旧注释提到的 `apply_karaoke` 函数
        // 在全仓库根本不存在），于是同一行歌词从换行那一帧起永远命中旧颜色，
        // 真机连拍取证：理论进度一路涨，截图上已唱像素恒定不动。
        //
        // 现在的做法：`LayoutKey` 带 `lit_split`（`karaoke_split()` 的字节偏移）与
        // `lit_colors`（两个颜色打包）。放**字节偏移**而不是 f32 比例：`karaoke_split`
        // 已 ceil 到整字符 ⇒ 同一个字符内多帧键不变、仍命中缓存，排版频率从 20 Hz
        // 降到「每跨一个字符一次」（约 2–5 Hz），既修了冻结又没退化成每帧重排。
        // 见 `LayoutKey::lit_split` 的注释与 `tests/karaoke_frames.rs`。
        // L5：逐字微动效同样需要无色的 buffer 与逐字符几何（即使没用软擦亮）。
        let colorless = item.needs_wipe_chars();
        let attrs = attrs_for(&text, item.weight);
        // 只有**两个**分支，边界由 `split_at` 自己兜住：
        //
        // - `byte == 0`：一个字都没唱 ⇒ 落到 `_` 分支，整行 `color`。
        // - `byte == text.len()`：整行都唱过 ⇒ `split_at` 给出 `(全文, "")`，
        //   第二个 span 是空串，效果就是整行 `lit_color`。
        //
        // # 这里踩过一个坑，值得记下来
        //
        // 我第一版写的是 `Some(byte) if byte > 0 && byte < text.len() =>`，
        // 人为把「全亮」排除在 rich-text 之外，于是 `lit_fraction = 1.0`
        // （每句歌词唱完的那一帧）反而**整行变白** —— 观感是「唱完就熄掉」。
        // 集成测试 `karaoke_splits_the_line_into_two_colors` /
        // `full_fraction_lights_everything` 抓到了。
        //
        // 后来我又加了一条专门的「全亮」分支，证伪时发现**它也删得掉**
        // （`split_at(len)` 的效果一样）—— 于是收回到现在这两条。
        // 记在这里是因为「边界看起来需要特判」是很容易复发的直觉。
        if colorless {
            // 软擦亮 / 逐字微动效：排版必须是**无色**的（`glyph.color` 全空），颜色才能在
            // 绘制时逐列通过 `default_color` 传入。若这里沿用 rich-text，颜色
            // 会被烘进缓存，而缓存键不能含逐帧 progress ⇒ 颜色冻在某一帧。
            buffer.set_text(&text, &attrs, Shaping::Advanced, None);
        } else {
            match item.karaoke_split() {
                Some(byte) if byte > 0 => {
                    let (lit_part, rest) = text.split_at(byte.min(text.len()));
                    let lit_attrs = attrs.clone().color(to_color(item.lit_color));
                    // cosmic-text 0.19 的 `set_rich_text` **不收 `&mut FontSystem`**
                    // （0.14 收，0.19 去掉了这个参数，改由 `shape_until_scroll` 才碰字体）。
                    buffer.set_rich_text(
                        [(lit_part, lit_attrs), (rest, attrs.clone().color(to_color(item.color)))],
                        &attrs,
                        Shaping::Advanced,
                        None,
                    );
                }
                _ => {
                    buffer.set_text(&text, &attrs, Shaping::Advanced, None);
                }
            }
        }
        buffer.shape_until_scroll(&mut self.font_system.borrow_mut(), false);

        // 单行时必须按**真实**文本宽度测量（不夹 `max_w`）：
        // 夹了就得到「最多和矩形一样宽」，`max_scroll` 恒 0，滚动永不生效。
        let measured_w = if item.single_line {
            measure_buffer_width(&buffer, f32::MAX)
        } else {
            measure_buffer_width(&buffer, max_w)
        };
        // 逐字符几何只在需要时建立：用真实 shaping 出来的字形位置
        // （`LayoutGlyph::x/w/start/end`）建立「字符下标 → 流动轴区间」。
        let wipe_chars = if colorless {
            build_wipe_chars(&buffer, &text, false)
        } else {
            Vec::new()
        };
        LayoutEntry {
            buffers: vec![buffer],
            measured_w,
            measured_h: 0.0,
            column_w: 0.0,
            vertical: false,
            wipe_chars,
            last_used: 0,
        }
    }

    /// 竖排排版：字形**正立**，一字一行，自上而下；v0.3 起**一句只占一列**，超长则竖向滚动。
    ///
    /// # 为什么这样才对
    ///
    /// 之前的做法是「横排 → 整幅旋转 90°」。整幅旋转只改坐标系、**不改字形朝向**，
    /// 所以每个字转完都是躺着的——真机截图里人要歪头才能读（用户原话
    /// 「你这歌词是他们横着的」）。要让字正立，就不能转它，只能按竖向排。
    ///
    /// cosmic-text 只做横排，所以这里用「**一行一个字**」来实现竖排：
    /// 行内只有一个字，视觉上就是自上而下的一列。
    ///
    /// 列宽用字号而不是实测步进宽度：CJK 是方块字，`font_px` 就是它的宽度；
    /// 混排的拉丁字母/数字会占不满一格，稍微松一点总比挤在一起好。
    ///
    /// # v0.3：为什么强制单列
    ///
    /// 用户要求：「一句只占一列，放不下就滚动，而不是折第二列」。
    ///
    /// 旧实现按 `cols = floor(max_w / glyph_w)` 折列。24 Epx 带宽能折 2 列，
    /// 于是 133 Epx 高的歌词区一屏能塞 2×11 = 22 字——看似容量翻倍，读起来
    /// 却是「读到列底要横着跳回下一列顶部」，眼睛在一条 24px 宽的竖缝里
    /// 来回找行首，观感极差。用户明确否掉了这种折列。
    ///
    /// 单列之后一屏容量 = `rows = floor(144 / 12) = 12` 字，比折列少 45%
    /// （用户要求选「甲」时已知情）。
    /// 换来的是「一列读到底」，剩下的字靠竖向滚动接上。
    ///
    /// # 为什么必须去掉 buffer 的高度上限（`Some(max_h)` → `None`）
    ///
    /// cosmic-text-0.19.0 `src/buffer.rs:261-264` 的 `LayoutRunIter::next()` 里有
    /// `if let Some(height) = self.height_opt { if line_y - layout_line.max_ascent > height { return None } }`
    /// ——**给了高度上限，超出一屏的字形根本不会被 shape，也不会出现在 `layout_runs()` 里**。
    /// 后果是 `measured_h` 恒 ≤ `rect.h`、`max_scroll` 恒 0、竖向滚动一次都不会发生。
    /// 这与横排 `single_line` 那条（见 `TextItem::single_line` 的注释）是同一个坑。
    fn layout_vertical(&mut self, item: &TextItem, rect: Rect) -> LayoutEntry {
        // 竖排的行距用**字号本身**而不是调用方给的 `line_px`（通常是 1.25 倍）：
        // CJK 是方块字，1.0em 逐字堆叠正好不重叠，能在同样高度里多放 2 个字。
        // 歌词区竖排只有 26px 宽 × 144px 高，一个字都浪费不起。
        let glyph_w = item.font_px.max(1.0);
        let line_px = glyph_w;
        let metrics = Metrics::new(item.font_px, line_px);
        let max_h = rect.h.max(1) as f32;

        // 一屏能放几个字；v0.3 起恒为 1 列（见函数注释）。
        let rows = ((max_h / line_px).floor() as usize).max(1);

        // 换行符没有意义（一个字符就是一行），先剔掉，避免排出一堆空行。
        let chars: Vec<char> = item.text.chars().filter(|c| *c != '\n' && *c != '\r').collect();
        let truncated = chars.len() > rows;

        // 超长策略在竖排上只有两种结果，与横排语义一致（AC-5.5 / §8.5）：
        // - `Ellipsis`（下一行）：截到「一屏减一格」再补 `…`，截完就放得下、不滚；
        // - `Clip`（当前行）：**全留**，靠滚动把末端送进来。
        // 截断放在拼字符列之前做，比排完再删行干净：省一次排版也省一次测量。
        let mut shown: Vec<char> = chars.clone();
        let with_ellipsis = truncated && matches!(item.overflow, Overflow::Ellipsis);
        if with_ellipsis {
            // 一屏 12 格，留一格给省略号 ⇒ 显示 11 个字 + `…`。
            shown.truncate(rows.saturating_sub(1));
        }

        // 一列 = 一次 buffer = 所有字用 `\n` 连成的竖条。
        let mut column = String::with_capacity(shown.len() * 3);
        for (i, ch) in shown.iter().enumerate() {
            if i > 0 {
                column.push('\n');
            }
            column.push(*ch);
        }
        if with_ellipsis {
            column.push('\n');
            column.push('…');
        }

        let attrs = attrs_for(&item.text, item.weight);
        let mut buffer = Buffer::new(&mut self.font_system.borrow_mut(), metrics);
        // 宽度给「一个字多一点」：单字行不会触发折行，但也不会被当成 0 宽。
        // **高度必须 `None`**，否则超出一屏的字会被 cosmic-text 直接丢掉（见函数注释）。
        buffer.set_size(Some(glyph_w + 1.0), None);
        buffer.set_wrap(cosmic_text::Wrap::None);
        buffer.set_text(&column, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.font_system.borrow_mut(), false);

        // 总高用真实排版结果量，而不是 `n * line_px` 自算：行高由字体度量决定，
        // `line_px` 只是我们给的目标值，两者在雅黑上不严格相等。差一点点会让
        // 「滚到末端」多露或少露字。`max` 兜底保证至少按目标行高算。
        let total_h = measure_buffer_height(&buffer).max(shown.len() as f32 * line_px);

        // 软擦亮：竖排的流动轴是 y，每个字占一行；逐字符几何取
        // `run.line_top..run.line_top + run.line_height`（见 `build_wipe_chars`）。
        let needs_wipe = item.needs_wipe_chars();
        let wipe_chars = if needs_wipe {
            let mut logical: String = shown.iter().collect();
            if with_ellipsis {
                logical.push('…');
            }
            build_wipe_chars(&buffer, &logical, true)
        } else {
            Vec::new()
        };

        LayoutEntry {
            buffers: vec![buffer],
            // 竖排的 x 向宽度就是一列字宽，`PreparedArea::left()` 的对齐算式仍需要它。
            measured_w: glyph_w,
            measured_h: total_h,
            column_w: glyph_w,
            vertical: true,
            wipe_chars,
            last_used: 0,
        }
    }

    /// 用二分找最长能放下的前缀，加省略号。
    ///
    /// **不读 cosmic-text 的 `LayoutRun` 内部结构**（版本间会变）。
    /// 只用 `Buffer::set_text` + 测量「是否有行超出宽度」这个公开行为。
    fn truncate_with_ellipsis(&mut self, buffer: &mut Buffer, item: &TextItem, max_w: f32) -> String {
        let attrs = attrs_for(&item.text, item.weight);
        let chars: Vec<char> = item.text.chars().collect();
        // 先试全文，放得下就不截
        buffer.set_text(&item.text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.font_system.borrow_mut(), false);
        if measure_buffer_width(buffer, max_w) <= max_w {
            return item.text.clone();
        }
        // 二分：找最长的、加上「…」后仍放得下的前缀
        let mut lo = 0usize;
        let mut hi = chars.len();
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let mut candidate: String = chars[..mid].iter().collect();
            candidate.push('…');
            buffer.set_text(&candidate, &attrs, Shaping::Advanced, None);
            buffer.shape_until_scroll(&mut self.font_system.borrow_mut(), false);
            if measure_buffer_width(buffer, max_w) <= max_w {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        let mut out: String = chars[..lo].iter().collect();
        out.push('…');
        out
    }

    /// 淘汰最久未用的一条。
    fn evict_lru(&mut self) {
        if let Some(k) = self
            .layout_cache
            .iter()
            .min_by_key(|(_, v)| v.last_used)
            .map(|(k, _)| k.clone())
        {
            self.layout_cache.remove(&k);
        }
    }
}

/// 第一趟算好、第二趟要用的每项参数。
///
/// 以前这里是个五元组；软擦亮还要 `lit_color / lit_fraction / font_px / soft_em /
/// align_ratio`，继续用元组会让第二趟的实参顺序变成「数位置」的地狱。
struct PendingArea {
    key: LayoutKey,
    rect: Rect,
    /// 可见裁剪窗（已换到排版坐标系）；`None` = 用 `rect`。
    clip_rect: Option<Rect>,
    align: TextAlign,
    align_ratio: Option<f32>,
    color: Rgba8,
    scroll_px: f32,
    lit_color: Rgba8,
    lit_fraction: Option<f32>,
    /// L5：真实词段 / 字形级进度（空 ⇒ 走旧的 `lit_fraction` 路径）。
    word_spans: Option<Vec<LyricWordSpan>>,
    /// 当前播放位置（毫秒）。
    playback_ms: f64,
    /// L5：逐字微动效配置（`None` = 关闭）。
    lyric_effect: Option<LyricEffectConfig>,
    /// 是否带任何擦亮数据（`lit_fraction` 或非空 `word_spans`）。
    has_karaoke: bool,
    font_px: f32,
    /// 已清洗的羽化宽度（em 比例，0 = 硬切/无擦亮）。
    soft_em: f32,
    /// 亚像素位移（物理像素；仅进入 `left()`/`top()`，不改排版与裁剪界）。
    subpixel: (f32, f32),
}

/// 预排版好的一个区域（借用 cache 里的 Buffer）。
#[derive(Clone, Copy)]
struct PreparedArea<'a> {
    buffer: &'a Buffer,
    measured_w: f32,
    item_rect: Rect,
    /// 可见裁剪窗（排版坐标系）；`None` = 用 `item_rect`。
    ///
    /// 与 `item_rect` 分开是为了竖排滚动的「顶格半露」：排版原点在槽顶之上，
    /// 但裁剪界仍在槽内。只影响 `TextBounds`，不影响 `left()`/`top()`。
    clip_rect: Option<Rect>,
    align: TextAlign,
    /// 连续对齐比例；`None` = 用 `align` 三档枚举。只影响 `left()`，不进缓存键。
    align_ratio: Option<f32>,
    color: Rgba8,
    /// 已夹好的滚动偏移（物理像素，≥0）。
    ///
    /// 只对 `Overflow::Clip` 有意义：`Ellipsis` 的文本已经截到放得下，
    /// 再滚就是让省略号跑出去。
    ///
    /// **方向不固定**：横排沿 x 轴（消费方是 [`PreparedArea::left`]），
    /// 竖排沿 y 轴（消费方是 [`PreparedArea::top`]）。这正是为什么需要
    /// `vertical` 这个字段——否则一个偏移会被两个轴同时消费，字直接跑出矩形。
    scroll_px: f32,
    /// 这一项是不是竖排排版的结果（决定 `scroll_px` 由哪个轴消费）。
    ///
    /// # 不区分会怎样（实测过，画面全白）
    ///
    /// 竖排时 `left()` 原本也会减 `scroll_px`：滚到第 40 像素时，26 Px 宽的
    /// 字符列被推出矩形左侧，整个歌词区只剩背景色——看起来像「竖排滚动没实现」，
    /// 其实是偏移减错了轴。所以两个轴必须互斥：竖排 `left()` 不减、`top()` 减，
    /// 横排反之。
    vertical: bool,
    /// 竖排时的列偏移（物理像素）：第 i 列右移 i × 列宽。
    ///
    /// 横排恒 0。v0.3 起竖排恒为单列，所以这个值实际上恒 0；
    /// 保留字段是为了让「多列排版」的路径不必在字段的语义上再做一次改动。
    column_offset: f32,
    /// 这一项要不要参与「整幅旋转」。
    ///
    /// 竖排项**不参与**（它已经在最终坐标系里排好了），所以这里恒 0；
    /// 横排项在整幅旋转时走中间纹理，带着 `rotation_deg`。
    rotation_deg: i32,
    /// 软擦亮的流动轴裁剪区间（TextArea 坐标系里的整数像素，`[lo, hi)`）。
    ///
    /// `None` = 用整项可见范围；`Some` 时横排裁 `left..right`、竖排裁 `top..bottom`。
    /// 同一个 buffer 靠这个字段被拆成多列/多行、各自带不同的 `color` 绘制。
    clip_flow: Option<(i32, i32)>,
    /// 亚像素位移（物理像素；仅进入 `left()`/`top()`，不改排版与裁剪界）。
    subpixel: (f32, f32),
}

impl PreparedArea<'_> {
    /// 根据对齐算出实际的 left。
    ///
    /// 滚动时**先按 `Start` 排**再整体左移：居中对齐的长歌词如果还居中，
    /// 滚起来会左右都露一半，读不出开头（AC-5.5 要求「左侧裁切、末端可见」，
    /// 也就是从左边开始读）。
    ///
    /// 竖排时**不减 `scroll_px`**：那个偏移属于 y 轴，由 [`top`](Self::top) 消费。
    /// 两个轴都减的话字会被横向推出带宽（见 `vertical` 字段的注释）。
    fn left(&self) -> f32 {
        let scrolling = self.scroll_px > 0.0 && !self.vertical;
        let base = if scrolling {
            self.item_rect.x as f32
        } else {
            // `align_ratio`（连续对齐，给动画用）优先；没有就退回枚举，
            // 0.0 / 0.5 / 1.0 与 Start / Center / End 的旧公式逐位一致。
            let ratio = self
                .align_ratio
                .filter(|r| r.is_finite())
                .map(|r| r.clamp(0.0, 1.0))
                .unwrap_or(match self.align {
                    TextAlign::Start => 0.0,
                    TextAlign::Center => 0.5,
                    TextAlign::End => 1.0,
                });
            let slack = (self.item_rect.w as f32 - self.measured_w).max(0.0);
            self.item_rect.x as f32 + slack * ratio
        };
        // 竖排的第 i 列整体右移；横排 `column_offset` 恒 0，不影响原行为。
        let scroll = if self.vertical { 0.0 } else { self.scroll_px };
        base + self.column_offset - scroll + self.subpixel.0
    }

    /// 竖排时消费滚动偏移：整体上移，于是**顶部裁切、底部可见**。
    ///
    /// glyphon-0.12.0 的 `prepare_glyph` 是按 `bounds` 四边裁像素的
    /// （`src/text_render.rs:580-616`），所以只要 `top()` 往上走、`bounds` 仍是
    /// 原矩形，超出的部分自然被裁掉，露出下面的字——这正是「滚到底能看到句尾」。
    ///
    /// `bounds` **不能跟着 `top()` 一起移动**：它已经恒等于 `item_rect`（见
    /// [`rotated_bounds`] 的 `rotation_deg == 0` 分支），再跟着动就是双重偏移，
    /// 滚动会「跳过」一段内容而不是平滑地把它送进来。
    fn top(&self) -> f32 {
        self.item_rect.y as f32 - if self.vertical { self.scroll_px } else { 0.0 } + self.subpixel.1
    }
}

/// 把「屏幕朝向」的矩形换成「横向排版坐标系」的矩形（竖排用）。
///
/// # 坐标系约定（与 `ROTATE_BLIT` 严格互逆）
///
/// 竖排时最终纹理是 `(W, H)`（如 48×360），中间横向纹理是 `(H, W)`（360×48）。
///
/// - **左侧任务栏**（`rotation_deg = 90`，顺时针）：
///   目标像素 `dst(x, y)` 采样中间纹理的 `src(y, W - x)`（`W = dst_w`）；
///   一个 dst 矩形 `(x, y, w, h)` 对应的 src 矩形是 `(y, W - (x + w), h, w)`。
/// - **右侧任务栏**（`rotation_deg = -90`，逆时针）：
///   目标像素 `dst(x, y)` 采样中间纹理的 `src(H - y, x)`（`H = dst_h`）；
///   对应 src 矩形是 `(H - (y + h), x, h, w)`。
///
/// 上面两式与 WGSL `ROTATE_BLIT`（`shader.rs`）的采样公式严格互逆，代码即按此实现。
///
/// 注意宽高**互换**（`w`/`h` 对调）：竖排时「长边」是 y 方向，横排排版时它变成 x 方向。
pub fn unrotate_rect(r: Rect, rotation_deg: i32, dst_w: u32, dst_h: u32) -> Rect {
    if rotation_deg == 0 || dst_w == 0 || dst_h == 0 {
        return r;
    }
    let (w, h) = (dst_w as i32, dst_h as i32);
    if rotation_deg > 0 {
        // 顺时针（Left）：src = (y, W - (x+w), h, w)
        //
        // 推导：顺时针下 dst(dx,dy) = mid(dy, SH-1-dx)，SH = dst_w = W。
        // dst 矩形沿 y 展开对应 src 的 x 方向（宽度换成高度）。
        Rect::from_xywh(r.y, w - (r.x + r.w), r.h, r.w)
    } else {
        // 逆时针（Right）：src = (H - (y+h), x, h, w)
        Rect::from_xywh(h - (r.y + r.h), r.x, r.h, r.w)
    }
}

/// 把「横向排版坐标系」的 `TextArea` 边界换算回屏幕朝向（给 glyphon 的 `TextBounds` 用）。
///
/// 中间纹理的尺寸是 `(dst_h, dst_w)`，所以边界就是 `0..dst_h × 0..dst_w`。
fn rotated_bounds(layout_rect: Rect, rotation_deg: i32, dst_w: u32, dst_h: u32) -> (i32, i32, i32, i32) {
    if rotation_deg == 0 {
        // 横排与「真竖排」都走这里：两者的矩形都已经是**最终坐标系**的。
        // 兜底夹到目标尺寸内，防止越界导致 glyphon 静默不画。
        let (max_w, max_h) = (dst_w as i32, dst_h as i32);
        (
            layout_rect.x.max(0),
            layout_rect.y.max(0),
            if max_w > 0 {
                (layout_rect.x + layout_rect.w).min(max_w)
            } else {
                layout_rect.x + layout_rect.w
            },
            if max_h > 0 {
                (layout_rect.y + layout_rect.h).min(max_h)
            } else {
                layout_rect.y + layout_rect.h
            },
        )
    } else {
        // 竖排：排版矩形已经是横向坐标系的（第一趟换算过），直接用它作裁剪界。
        // 兜底夹到中间纹理尺寸内，防止越界导致 glyphon 静默不画。
        let max_w = dst_h as i32;
        let max_h = dst_w as i32;
        (
            layout_rect.x.max(0),
            layout_rect.y.max(0),
            (layout_rect.x + layout_rect.w).min(max_w),
            (layout_rect.y + layout_rect.h).min(max_h),
        )
    }
}

/// 量一个已排版的 `Buffer` 的**总高**（竖排滚动轴上的内容长度）。
///
/// 取「最后一行下沿”而不是 `行数 × line_px`：行高由字体度量决定，
/// 我们给 `Metrics` 的 `line_px` 只是目标值，雅黑上两者不严格相等。
/// 差一点点会让「滚到末端」多露或少露个字。
///
/// 用 `layout_runs()` 的公开字段 `line_top + line_height`，不碰内部结构
/// （与 [`measure_buffer_width`] 同一口径）。
fn measure_buffer_height(buffer: &Buffer) -> f32 {
    let mut h: f32 = 0.0;
    for run in buffer.layout_runs() {
        h = h.max(run.line_top + run.line_height);
    }
    if h.is_finite() { h } else { 0.0 }
}

/// 量一个已排版的 `Buffer` 的实际宽度。
///
/// **不读 `LayoutRun` 内部结构**（版本间会变）。
/// cosmic-text 的公开 API 里没有「排版宽度」的getter，所以这里用
/// `buffer.layout_runs()` 的**公开迭代器**累加每个 run 的 `line_w`——
/// 这是 public API（不是内部结构），且在 0.19 里稳定。
fn measure_buffer_width(buffer: &Buffer, max_w: f32) -> f32 {
    let mut w: f32 = 0.0;
    for run in buffer.layout_runs() {
        // `line_w` 是该行的实际宽度（cosmic-text 的公开字段）
        w = w.max(run.line_w);
    }
    if w.is_finite() { w.min(max_w) } else { 0.0 }
}

/// 按文本内容选字体（含假名用日文字体）。
fn attrs_for(text: &str, weight: Weight) -> Attrs<'static> {
    let families = fallback_families(text);
    Attrs::new().family(Family::Name(families[0])).weight(weight)
}

/// 转成 glyphon 的颜色。
fn to_color(c: Rgba8) -> Color {
    Color::rgba(c.r, c.g, c.b, c.a)
}

/// 把两个颜色打包成一个 `u64`，供 [`LayoutKey::lit_colors`] 用。
fn pack_colors(rest: Rgba8, lit: Rgba8) -> u64 {
    let one = (u64::from(rest.r) << 24) | (u64::from(rest.g) << 16) | (u64::from(rest.b) << 8) | u64::from(rest.a);
    let two = (u64::from(lit.r) << 24) | (u64::from(lit.g) << 16) | (u64::from(lit.b) << 8) | u64::from(lit.a);
    (one << 32) | two
}

// ---- 软逐字擦亮（batch 3）的纯逻辑 ----

/// 清洗软擦亮的羽化宽度：非有限值（NaN/±inf）按 0（旧硬切）处理，其余夹到 0..=1。
fn sanitize_soft_em(feather_em: f32) -> f32 {
    if feather_em.is_finite() {
        feather_em.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// 软擦亮的缓存键桶：`0` = 旧硬切/不软；其余是 1/1000 em 的整数桶。
///
/// 量化只是为了不因同一个风格的浮点尾数多占缓存；桶本身进键是为了让
/// 「软模式」与「硬模式（颜色烘进 buffer）」的缓存条目绝不混用。
fn soft_feather_bucket(feather_em: f32) -> u16 {
    let em = sanitize_soft_em(feather_em);
    if em <= 0.0 {
        0
    } else {
        (em * 1000.0).round().clamp(1.0, 1000.0) as u16
    }
}

/// 逐字进度的清洗，与 [`TextItem::with_karaoke`] 同一口径：
/// 非有限值当「全亮」（失效方向可恢复），有限值夹到 `0..=1`。
fn sanitize_progress(fraction: f32) -> f32 {
    if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

/// 逻辑字符下标（不含 `\n` / `\r`）→ 原文本的字节偏移。
///
/// `logical_index >= 逻辑字符数` 时返回 `text.len()`；`logical_index == 0` 返回 0
/// （包含开头的换行符，rich-text 的第一个 span 为空串之外的换行不会变色）。
fn logical_char_byte_offset(text: &str, logical_index: usize) -> usize {
    if logical_index == 0 {
        return 0;
    }
    let mut count = 0usize;
    for (byte, ch) in text.char_indices() {
        if ch == '\n' || ch == '\r' {
            continue;
        }
        if count == logical_index {
            return byte;
        }
        count += 1;
    }
    text.len()
}

/// 一个字符沿擦亮流动轴的排版坐标区间（横排是 x，竖排是 y）。
#[derive(Debug, Clone, Copy, PartialEq)]
struct WipeChar {
    start: f32,
    len: f32,
}

impl WipeChar {
    fn end(self) -> f32 {
        self.start + self.len
    }
}

/// 把字节偏移换成它前面有多少个字符（落在字符中间时退到前一个边界）。
fn byte_to_char_index(s: &str, byte: usize) -> usize {
    let mut b = byte.min(s.len());
    while b > 0 && !s.is_char_boundary(b) {
        b -= 1;
    }
    s[..b].chars().count()
}

/// 把「没被任何字形认领的字符槽」收尾成零宽区间（起点沿用上一个已知的末端）。
fn finalize_wipe(slots: Vec<Option<WipeChar>>) -> Vec<WipeChar> {
    let mut last_end = 0.0f32;
    slots
        .into_iter()
        .map(|slot| match slot {
            Some(w) => {
                last_end = last_end.max(w.end());
                w
            }
            None => WipeChar {
                start: last_end,
                len: 0.0,
            },
        })
        .collect()
}

/// 把 `[start_char, end_char)` 里还没被字形认领的字符槽，在
/// `[left, right]` 之间**按字符数均分**（空格的兜底：没有自己的簇时，
/// 用上一个簇的末端与下一个簇的起点 / `line_w` 当边界）。
///
/// 已经被别的视觉行填过的槽不覆盖；越界的槽直接忽略（不 panic）。
fn fill_gap_slots(
    slots: &mut [Option<WipeChar>],
    base: usize,
    start_char: usize,
    end_char: usize,
    left: f32,
    right: f32,
) {
    if end_char <= start_char {
        return;
    }
    let n = end_char - start_char;
    let right = right.max(left);
    let step = (right - left) / n as f32;
    for k in 0..n {
        let Some(slot) = slots.get_mut(base + start_char + k) else {
            continue;
        };
        if slot.is_none() {
            *slot = Some(WipeChar {
                start: left + step * k as f32,
                len: step,
            });
        }
    }
}

/// 从真实 shaping 结果建立「字符下标 → 流动轴区间」的地图（软擦亮用）。
///
/// # 规则
///
/// - 字符下标空间 = 实际排版的**逻辑字符**（横向按 `\n` 分逻辑行、不数换行符；
///   竖排一字一行，同样不数分隔用的 `\n`）。`shaped_text` 必须与喂给 buffer 的
///   文本一致（竖排传去掉 `\n` 之后的字列）。
/// - 横向：字形簇 `glyph.start..glyph.end` 覆盖的字符平分该簇的 `glyph.w`，
///   起点是 `glyph.x` —— 这就是「cluster glyph x + local × cluster width」。
/// - 空格没有字形簇：在前后两个簇的边界之间按字符数均分（`next cluster boundary`
///   兜底），首尾空格分别贴齐行首 0 与 `run.line_w`。
/// - 竖排：每个字一行，区间是 `run.line_top .. run.line_top + run.line_height`
///   （`glyph.y` 在「一字一行」的排法里恒 0；行盒才是滚动/裁切的单位）。
///
/// 返回的 `Vec` 长度 = 逻辑字符数；没有被任何 run 覆盖的字符给零宽（不 panic）。
fn build_wipe_chars(buffer: &Buffer, shaped_text: &str, vertical: bool) -> Vec<WipeChar> {
    if vertical {
        let logical: Vec<char> = shaped_text.chars().filter(|c| *c != '\n' && *c != '\r').collect();
        let mut slots: Vec<Option<WipeChar>> = vec![None; logical.len()];
        let mut ci = 0usize;
        for run in buffer.layout_runs() {
            // 竖排是 layout_vertical 用 '\n' 堆出来的一字一行：glyph.y 都是 0，
            // 流动轴上的字格就是这一行的行盒。加 glyph.y 是为了万一将来改用
            // 带 y_advance 的竖排 shaping 时，字形偏移仍落在行盒内。
            let glyph_y = run.glyphs.first().map(|g| g.y).unwrap_or(0.0);
            let top = run.line_top + glyph_y;
            let span = WipeChar {
                start: top,
                len: run.line_height.max(0.0),
            };
            for _ in run.text.chars() {
                if ci < slots.len() {
                    slots[ci] = Some(span);
                }
                ci += 1;
            }
        }
        return finalize_wipe(slots);
    }

    // 横向：逻辑行要和 cosmic-text 的 BufferLine 对齐。`\r` 不属于行文本，
    // 先剔掉，免得 `line_i` 与 `split('\n')` 的下标错位。
    let logical: String = shaped_text.chars().filter(|c| *c != '\r').collect();
    let lines: Vec<&str> = logical.split('\n').collect();
    let mut line_base: Vec<usize> = Vec::with_capacity(lines.len());
    let mut total = 0usize;
    for line in &lines {
        line_base.push(total);
        total += line.chars().count();
    }
    let mut slots: Vec<Option<WipeChar>> = vec![None; total];

    for run in buffer.layout_runs() {
        let Some(&base) = line_base.get(run.line_i) else {
            continue;
        };
        let line = lines[run.line_i];
        let line_chars = line.chars().count();

        // (字符起点, 字符终点, x, w)：一个字形簇覆盖的字符区间与它的步进。
        let mut clusters: Vec<(usize, usize, f32, f32)> = Vec::with_capacity(run.glyphs.len());
        for glyph in run.glyphs.iter() {
            let cs = byte_to_char_index(line, glyph.start).min(line_chars);
            let ce = byte_to_char_index(line, glyph.end.max(glyph.start)).min(line_chars);
            let ce = ce.max(cs);
            let x = if glyph.x.is_finite() { glyph.x } else { 0.0 };
            let w = if glyph.w.is_finite() { glyph.w.max(0.0) } else { 0.0 };
            clusters.push((cs, ce, x, w));
        }

        // 1) 有字形的簇：簇宽按字符数均分（连字/合字也能逐字符推进）。
        for &(cs, ce, x, w) in &clusters {
            let n = ce.saturating_sub(cs);
            if n == 0 || cs >= line_chars {
                continue;
            }
            let cw = w / n as f32;
            for k in 0..n {
                let gi = base + cs + k;
                if gi < total {
                    slots[gi] = Some(WipeChar {
                        start: x + cw * k as f32,
                        len: cw,
                    });
                }
            }
        }

        // 2) 没有字形簇的字符（空格等）：夹在相邻簇边界之间，按字符数均分。
        //    这里用的是**同一视觉行内**的前后簇；跨行（折行）的字符留给下一行处理，
        //    已经由上一行填过的槽不会重复覆盖。
        let mut prev_end_char = 0usize;
        let mut prev_end_x = 0.0f32;
        for &(cs, ce, x, w) in &clusters {
            if cs > prev_end_char {
                fill_gap_slots(&mut slots, base, prev_end_char, cs, prev_end_x, x);
            }
            prev_end_char = prev_end_char.max(ce);
            prev_end_x = prev_end_x.max(x + w);
        }
        // 行尾空格：延伸到 run.line_w（若 shaping 把尾随空格算进 `line_w`）。
        if prev_end_char < line_chars {
            fill_gap_slots(&mut slots, base, prev_end_char, line_chars, prev_end_x, run.line_w);
        }
    }
    finalize_wipe(slots)
}

/// 软擦亮的光标：沿流动轴的**排版坐标**（横排 x、竖排 y）。
///
/// `exact = char_count × progress`，`char_idx = floor(exact)`、`local = exact − char_idx`；
/// 在第 `char_idx` 个字符自己的区间上线性插值：`start + local × len`。
/// 这样中英混排时每个字符无论宽窄都占同样多的「进度」，而不是按宽度比例漂移。
/// `progress` 应已清洗到 `0..=1`；空地图返回 `None`。
fn soft_cursor(wipe: &[WipeChar], progress: f32) -> Option<f32> {
    let n = wipe.len();
    if n == 0 {
        return None;
    }
    let exact = n as f32 * progress.clamp(0.0, 1.0);
    let idx = (exact.floor() as usize).min(n - 1);
    // `exact` 在 progress < 1 时理论上 < n；浮点舍入可能让它刚好等于 n，
    // 这时 idx 已被夹到 n-1、local 夹到 1，光标落在最后一个字符末端。
    let local = (exact - idx as f32).clamp(0.0, 1.0);
    let c = wipe[idx];
    Some(c.start + local * c.len)
}

/// 把一段可见的流动轴像素区间切成「连续同色」的区段。
///
/// - 输入 `flow_lo..flow_hi` 是 TextArea 坐标系里的整数像素范围（横排是列、竖排是行）；
/// - `cursor` 是同一坐标系里的光标位置，`band` 是过渡带总宽（≥1px），以光标为中心；
/// - 第 p 个像素的中心是 `p + 0.5`，`t = (center − cursor) / band + 0.5`，
///   夹到 `0..=1`：`0` = `lit`，`1` = `rest`，`lit.mix(rest, t)`。
///
/// 过渡带之外 `t` 被夹成 0/1 ⇒ 连续多列颜色相同，自然合并成整块 `lit` / `rest`；
/// 带内每一列按量化后的 `Rgba8` 是否相同合并。返回值按位置升序、互不重叠。
fn wipe_segments(
    flow_lo: i32,
    flow_hi: i32,
    cursor: f32,
    band: f32,
    lit: Rgba8,
    rest: Rgba8,
) -> Vec<(i32, i32, Rgba8)> {
    if flow_hi <= flow_lo {
        return Vec::new();
    }
    let band = if band.is_finite() { band.max(1.0) } else { 1.0 };
    let color_at = |p: i32| -> Rgba8 {
        let center = p as f32 + 0.5;
        let t = ((center - cursor) / band + 0.5).clamp(0.0, 1.0);
        lit.mix(rest, t)
    };
    let mut segs: Vec<(i32, i32, Rgba8)> = Vec::new();
    let mut seg_start = flow_lo;
    let mut seg_color = color_at(flow_lo);
    for p in (flow_lo + 1)..flow_hi {
        let c = color_at(p);
        if c != seg_color {
            segs.push((seg_start, p, seg_color));
            seg_start = p;
            seg_color = c;
        }
    }
    segs.push((seg_start, flow_hi, seg_color));
    segs
}

/// 把「软擦亮沿流动轴的裁剪区间」并进 `rotated_bounds` 给出的整项可见界。
///
/// 横排（`vertical == false`）只收窄 `left..right`；竖排只收窄 `top..bottom`。
/// 收窄后没有面积就返回 `None`（该列/行不画）。
fn clip_flow_bounds(
    bounds: (i32, i32, i32, i32),
    vertical: bool,
    clip_flow: Option<(i32, i32)>,
) -> Option<(i32, i32, i32, i32)> {
    let (mut bl, mut bt, mut br, mut bb) = bounds;
    if let Some((lo, hi)) = clip_flow {
        if vertical {
            bt = bt.max(lo);
            bb = bb.min(hi);
        } else {
            bl = bl.max(lo);
            br = br.min(hi);
        }
    }
    if br <= bl || bb <= bt {
        None
    } else {
        Some((bl, bt, br, bb))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meowody_core::Rect;

    fn r(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect::from_xywh(x, y, w, h)
    }

    // ---- P0-C 字重 ----

    /// `attrs_for` 必须把 weight **真的**写进 `Attrs`。
    ///
    /// # 这条挡的是什么（证伪时抓到的真缺口）
    ///
    /// 我把 `attrs_for` 里的 `.weight(weight)` 改成 `.weight(Weight::NORMAL)`
    /// 之后，**render 层 108 条测试全绿**、app 层两条新测试也全绿
    /// —— 因为 app 层只断言 `TextItem.weight` 这个**字段**，
    /// 而字段设了不等于画出来。中间少这一环，整个功能是静默失效的：
    /// 画面只是「层级变平」，没有任何崩溃或错位可以察觉。
    ///
    /// 所以必须在**真正产出 `Attrs` 的地方**钉一次。
    #[test]
    fn attrs_carry_the_requested_weight() {
        let bold = attrs_for("一二三", Weight::BOLD);
        assert_eq!(bold.weight, Weight::BOLD, "粗体必须传进 Attrs");

        let normal = attrs_for("一二三", Weight::NORMAL);
        assert_eq!(normal.weight, Weight::NORMAL, "常规字重必须传进 Attrs");

        assert_ne!(bold.weight, normal.weight, "两档必须真的不同");
    }

    /// `with_emphasis` 必须设成粗体，且 `is_emphasized` 与之口径一致。
    ///
    /// 证伪：把 `with_emphasis` 里的 `Weight::BOLD` 改成 `Weight::NORMAL`，本测试红。
    #[test]
    fn with_emphasis_marks_the_item_bold() {
        let plain = TextItem::new("x", 12.0, 15.0, Rgba8::WHITE, r(0, 0, 48, 20));
        assert!(!plain.is_emphasized(), "默认不加粗");

        let em = plain.with_emphasis();
        assert!(em.is_emphasized(), "with_emphasis 之后必须是粗体");
        assert_eq!(em.weight, Weight::BOLD);
    }

    // ---- AC-5.5 滚动 ----

    /// `with_scroll_px` 必须把负值夹成 0（负偏移会把文字推出左边界）。
    #[test]
    fn scroll_px_rejects_negative() {
        let t = TextItem::new("x", 12.0, 15.0, Rgba8::WHITE, r(0, 0, 48, 20)).with_scroll_px(-30.0);
        assert_eq!(t.scroll_px, 0.0);
    }

    /// 默认不滚（短歌词不动）。
    #[test]
    fn scroll_px_defaults_to_zero() {
        let t = TextItem::new("x", 12.0, 15.0, Rgba8::WHITE, r(0, 0, 48, 20));
        assert_eq!(t.scroll_px, 0.0);
    }

    /// 滚动时起点必须从矩形左边开始（不能居中，否则两头都露一半）。
    #[test]
    fn scrolling_text_aligns_to_the_left_edge() {
        let rect = r(10, 0, 100, 20);
        let area = PreparedArea {
            buffer: unreachable_buffer(),
            measured_w: 300.0,
            item_rect: rect,
            clip_rect: None,
            align: TextAlign::Center,
            align_ratio: None,
            color: Rgba8::WHITE,
            scroll_px: 40.0,
            vertical: false,
            column_offset: 0.0,
            rotation_deg: 0,
            clip_flow: None,
            subpixel: (0.0, 0.0),
        };
        // 居中且不滚时 left = 10 + (100 - 300).max(0)/2 = 10；滚动后 10 - 40 = -30。
        assert!(
            (area.left() - (-30.0)).abs() < 0.01,
            "滚动时 left 应为 -30，实际 {}",
            area.left()
        );
    }

    /// 不滚时对齐照旧（Center 仍然居中）。
    #[test]
    fn non_scrolling_text_keeps_alignment() {
        let rect = r(10, 0, 100, 20);
        let area = PreparedArea {
            buffer: unreachable_buffer(),
            measured_w: 60.0,
            item_rect: rect,
            clip_rect: None,
            align: TextAlign::Center,
            align_ratio: None,
            color: Rgba8::WHITE,
            scroll_px: 0.0,
            vertical: false,
            column_offset: 0.0,
            rotation_deg: 0,
            clip_flow: None,
            subpixel: (0.0, 0.0),
        };
        assert!(
            (area.left() - 30.0).abs() < 0.01,
            "居中 left 应为 30，实际 {}",
            area.left()
        );
    }

    /// 构造一个不会真正被读取的 `Buffer`：`left()` 是纯算术，不碰 buffer。
    ///
    /// 用 `unreachable!()` 而不是 `unsafe` 造空指针：`PreparedArea` 的
    /// `buffer` 字段在 `left()` / `top()` 里完全没用到，但类型要求它存在。
    /// 用 `Box::leak` 造一个真的：`FontSystem` 初始化要几百毫秒，
    /// 而这些测试只验证算术，不值得付那个代价——所以用 `OnceLock` 共享一个。
    fn unreachable_buffer() -> &'static Buffer {
        use std::sync::OnceLock;
        static BUF: OnceLock<&'static Buffer> = OnceLock::new();
        BUF.get_or_init(|| {
            let mut fs = cosmic_text::FontSystem::new();
            let b = Box::new(Buffer::new(&mut fs, Metrics::new(12.0, 15.0)));
            Box::leak(b)
        })
    }

    // ---- v0.3 竖排滚动：两个轴必须互斥 ----

    /// 竖排的滚动偏移由 `top()` 消费，`left()` **一点都不许减**。
    ///
    /// 证伪方式（真跑过）：把 `left()` 里的 `scroll = if self.vertical { 0.0 }`
    /// 改回 `self.scroll_px`，本测试立刻红——因为 `left()` 会变成 22 - 40 = -18，
    /// 一列 12 Epx 宽的字被推出 26 Epx 的带宽，画面上只剩背景色。
    #[test]
    fn vertical_scroll_moves_top_not_left() {
        let rect = r(22, 216, 26, 144);
        let area = PreparedArea {
            buffer: unreachable_buffer(),
            measured_w: 12.0,
            item_rect: rect,
            clip_rect: None,
            align: TextAlign::Start,
            align_ratio: None,
            color: Rgba8::WHITE,
            scroll_px: 40.0,
            vertical: true,
            column_offset: 0.0,
            rotation_deg: 0,
            clip_flow: None,
            subpixel: (0.0, 0.0),
        };
        assert!(
            (area.left() - 22.0).abs() < 0.01,
            "竖排 left 必须留在带宽起点 22，实际 {}（横向被滚动偏移推走了）",
            area.left()
        );
        assert!(
            (area.top() - 176.0).abs() < 0.01,
            "竖排 top 应为 216-40=176，实际 {}（竖向滚动没生效）",
            area.top()
        );
    }

    /// 横排不受影响：偏移仍由 `left()` 消费，`top()` 不动。
    ///
    /// 这条是上一条的对照。只改一条路径而另一条跟着坏，是最容易漏的回归，
    /// 所以两个方向各钉一条。
    #[test]
    fn horizontal_scroll_moves_left_not_top() {
        let rect = r(10, 4, 100, 20);
        let area = PreparedArea {
            buffer: unreachable_buffer(),
            measured_w: 300.0,
            item_rect: rect,
            clip_rect: None,
            align: TextAlign::Start,
            align_ratio: None,
            color: Rgba8::WHITE,
            scroll_px: 40.0,
            vertical: false,
            column_offset: 0.0,
            rotation_deg: 0,
            clip_flow: None,
            subpixel: (0.0, 0.0),
        };
        assert!((area.left() - (-30.0)).abs() < 0.01, "横排 left 应为 10-40=-30");
        assert!((area.top() - 4.0).abs() < 0.01, "横排 top 不许被滚动偏移影响");
    }

    /// `measure_buffer_height` 必须量出「所有行堆起来的高度」，而不是首行高度。
    ///
    /// 这是竖向滚动的地基：量出来若恒等于一个行高，`max_scroll` 恒 0，
    /// 滚一次都不会发生（而且测试不会报错，只是永远看不到句尾）。
    #[test]
    fn measure_buffer_height_sums_all_lines() {
        let mut fs = cosmic_text::FontSystem::new();
        let metrics = Metrics::new(12.0, 12.0);
        let mut buf = Buffer::new(&mut fs, metrics);
        buf.set_size(Some(13.0), None);
        buf.set_wrap(cosmic_text::Wrap::None);
        let text = "一\n二\n三\n四";
        buf.set_text(text, &attrs_for(text, Weight::NORMAL), Shaping::Advanced, None);
        buf.shape_until_scroll(&mut fs, false);
        let h = measure_buffer_height(&buf);
        assert!(h >= 44.0, "四行 12px 的字堆起来应 ≥44（首行 baseline 起算），实际 {h}");
        assert!(h.is_finite(), "高度必须是有限值");
    }

    /// 关键前提：**高度上限必须为 `None`**，否则超出一屏的字直接不被排版。
    ///
    /// cosmic-text-0.19.0 `src/buffer.rs:261-264` 在 `height_opt` 有值时会把
    /// 超出 `height` 的行直接从迭代里截断。这条测试把那个行为钉成「已知事实」，
    /// 免得日后有人「顺手」把 `layout_vertical` 的 `None` 改回 `Some(max_h)`：
    /// 一改，`measure_buffer_height` 只会返回一屏高，滚动就永远不动，
    /// 而且**不会有任何报错**。
    #[test]
    fn buffer_height_limit_truncates_shape() {
        let mut fs = cosmic_text::FontSystem::new();
        let metrics = Metrics::new(12.0, 12.0);
        let text = "一\n二\n三\n四\n五\n六";
        let limited = {
            let mut b = Buffer::new(&mut fs, metrics);
            b.set_size(Some(13.0), Some(12.0));
            b.set_wrap(cosmic_text::Wrap::None);
            b.set_text(text, &attrs_for(text, Weight::NORMAL), Shaping::Advanced, None);
            b.shape_until_scroll(&mut fs, false);
            measure_buffer_height(&b)
        };
        let unlimited = {
            let mut b = Buffer::new(&mut fs, metrics);
            b.set_size(Some(13.0), None);
            b.set_wrap(cosmic_text::Wrap::None);
            b.set_text(text, &attrs_for(text, Weight::NORMAL), Shaping::Advanced, None);
            b.shape_until_scroll(&mut fs, false);
            measure_buffer_height(&b)
        };
        assert!(
            unlimited > limited * 2.0,
            "设高度上限时六行字只量出 {limited}，不设时量出 {unlimited}：\
             说明限高确实会丢行（这正是竖排必须传 None 的原因）"
        );
    }

    // ---- TextItem ----

    #[test]
    fn text_item_defaults() {
        let t = TextItem::new("歌词", 24.0, 30.0, Rgba8::WHITE, r(0, 0, 200, 30));
        assert_eq!(t.align, TextAlign::Start);
        assert_eq!(t.overflow, Overflow::Clip);
        assert!(!t.is_empty());
    }

    #[test]
    fn empty_text_is_detected() {
        assert!(TextItem::new("", 24.0, 30.0, Rgba8::WHITE, r(0, 0, 200, 30)).is_empty());
        assert!(TextItem::new("   ", 24.0, 30.0, Rgba8::WHITE, r(0, 0, 200, 30)).is_empty());
        // 零尺寸矩形也不画
        assert!(TextItem::new("x", 24.0, 30.0, Rgba8::WHITE, r(0, 0, 0, 30)).is_empty());
        // 零字号不画
        assert!(TextItem::new("x", 0.0, 30.0, Rgba8::WHITE, r(0, 0, 200, 30)).is_empty());
    }

    #[test]
    fn builder_methods_work() {
        let t = TextItem::new("a", 12.0, 16.0, Rgba8::WHITE, r(0, 0, 100, 16))
            .with_align(TextAlign::Center)
            .with_overflow(Overflow::Ellipsis);
        assert_eq!(t.align, TextAlign::Center);
        assert_eq!(t.overflow, Overflow::Ellipsis);
    }

    // ---- 对齐计算（纯逻辑，不需要 GPU）----

    #[test]
    fn align_start_is_left_edge() {
        // 不构造真实 Buffer 的路径单独测：直接算公式
        let rect = r(10, 0, 200, 30);
        assert_eq!(align_left(rect, 80.0, TextAlign::Start), 10.0);
    }

    #[test]
    fn align_center_centers_by_measured_width() {
        let rect = r(10, 0, 200, 30);
        // (200 - 80)/2 = 60 ⇒ 10 + 60 = 70
        assert_eq!(align_left(rect, 80.0, TextAlign::Center), 70.0);
    }

    #[test]
    fn align_end_right_aligns() {
        let rect = r(10, 0, 200, 30);
        // 10 + (200-80) = 130
        assert_eq!(align_left(rect, 80.0, TextAlign::End), 130.0);
    }

    #[test]
    fn align_never_goes_negative_when_text_too_wide() {
        let rect = r(10, 0, 200, 30);
        // 文本比可用宽度还宽时，起点仍是左边（不能跑到矩形外面去）
        assert_eq!(align_left(rect, 500.0, TextAlign::Center), 10.0);
        assert_eq!(align_left(rect, 500.0, TextAlign::End), 10.0);
    }

    /// 与 `PreparedArea::left` 同一个公式的纯函数版本（便于无 GPU 单测）。
    fn align_left(rect: Rect, measured: f32, align: TextAlign) -> f32 {
        let slack = (rect.w as f32 - measured).max(0.0);
        match align {
            TextAlign::Start => rect.x as f32,
            TextAlign::Center => rect.x as f32 + slack / 2.0,
            TextAlign::End => rect.x as f32 + slack,
        }
    }

    // ---- 颜色转换 ----

    #[test]
    fn color_conversion_is_straightforward() {
        let c = to_color(Rgba8::rgba(10, 20, 30, 200));
        assert_eq!(c.r(), 10);
        assert_eq!(c.g(), 20);
        assert_eq!(c.b(), 30);
        assert_eq!(c.a(), 200);
    }

    // ---- 常量 ----

    #[test]
    fn font_family_is_a_windows_builtin() {
        assert_eq!(FONT_FAMILY, "DengXian");
        assert_eq!(PUNCT_FAMILY, "Microsoft YaHei UI");
        assert_eq!(FALLBACK_FAMILY, "Yu Gothic UI");
    }

    /// 竖排标点必须走雅黑、正文走等线（用户 2026-12-15 换字体裁决的接线守卫）。
    ///
    /// 证伪：把 `fallback_families` 里 `has_vert_punct` 分支删掉 ⇒
    /// 标点会选到等线 ⇒ 本测试红。
    #[test]
    fn vertical_punct_uses_yahei_body_uses_dengxian() {
        // 正文汉字 → 等线
        let body = fallback_families("歌词正文");
        assert_eq!(body[0], "DengXian", "正文必须用等线（更圆润）");

        // 竖排标点（U+FE12 是 。的竖排形）→ 雅黑，等线缺码点/墨迹错位
        let punct = fallback_families("\u{FE12}");
        assert_eq!(punct[0], "Microsoft YaHei UI", "竖排标点必须保雅黑");

        // 假名仍走日文字体
        let kana = fallback_families("ありがとう");
        assert_eq!(kana[0], "Yu Gothic UI", "假名仍走日文字体");

        // U+FE45（等线缺的码点之一）也必须走雅黑
        let fe45 = fallback_families("\u{FE45}");
        assert_eq!(fe45[0], "Microsoft YaHei UI", "U+FE45 等线缺码点，必须走雅黑");
    }

    #[test]
    fn cache_capacity_is_bounded() {
        assert_eq!(LAYOUT_CACHE_CAPACITY, 128);
    }

    // ---- 竖排坐标换算（与 ROTATE_BLIT 严格互逆）----

    /// 左侧任务栏（顺时针 90）：矩形宽高互换，且沿 y 轴翻转。
    /// 左侧任务栏（顺时针 90）：矩形换轴后的位置必须与真值旋转一致。
    #[test]
    fn unrotate_rect_clockwise_matches_true_rotation() {
        // 屏幕 48x360 → 中间纹理 360x48。
        // 取一个不对称的小矩形 (0, 100, 48, 60)：贴近厚度的整条 + 从 y=100 起。
        let r = unrotate_rect(r(0, 100, 48, 60), 90, 48, 360);
        // 顺时针下 dst(dx,dy) = mid(dy, 47-dx)：
        //   dst x∈[0,48) ⟹ src y ∈ (0,48]  ；dst y∈[100,160) ⟹ src x ∈ [100,160)
        assert_eq!((r.x, r.y, r.w, r.h), (100, 0, 60, 48));
    }

    /// 右侧任务栏（逆时针 90）：矩形换轴后的位置必须与真值旋转一致。
    #[test]
    fn unrotate_rect_counter_clockwise_matches_true_rotation() {
        let r = unrotate_rect(r(0, 100, 48, 60), -90, 48, 360);
        // 逆时针下 dst(dx,dy) = mid(359-dy, dx)：
        //   dst x∈[0,48) ⟹ src y ∈ [0,48) ；dst y∈[100,160) ⟹ src x ∈ (200,260]
        assert_eq!((r.x, r.y, r.w, r.h), (200, 0, 60, 48));
    }

    /// `unrotate_rect` 必须与 `ROTATE_BLIT` 的采样公式**严格互逆**。
    ///
    /// 这条是上面两个方向检查的合成：取 dst 上任意一点，先用 `unrotate_rect`
    /// 把矩形搬到中间纹理坐标，再按着色器公式映射回去，必须回到原点。
    /// 两个分支同时写反时，各自的「单看」断言都可能通过，只有互逆检查抓得住。
    #[test]
    fn unrotate_rect_is_inverse_of_shader_formula() {
        let (dw, dh) = (48i32, 360i32);
        for deg in [90i32, -90] {
            for &(x, y, w_, h_) in &[(0, 12, 24, 133), (24, 12, 24, 133), (0, 0, 48, 360), (5, 200, 30, 40)] {
                let src = unrotate_rect(Rect::from_xywh(x, y, w_, h_), deg, dw as u32, dh as u32);
                // 着色器：顺时针 src=(dy, W-dx)、逆时针 src=(h-dy, dx)
                let (sx0, sy0) = if deg > 0 {
                    (y as f32, (dw - x) as f32)
                } else {
                    ((dh - y) as f32, x as f32)
                };
                let (sx1, sy1) = if deg > 0 {
                    ((y + h_) as f32, (dw - (x + w_)) as f32)
                } else {
                    ((dh - (y + h_)) as f32, (x + w_) as f32)
                };
                // 两个对角点都必须落在 unrotate 后的矩形边界上（容许 1px 的
                // 半开区间差异：着色器按像素中心采样，矩形按半开区间表示）。
                for (px, py) in [(sx0, sy0), (sx1, sy1)] {
                    let in_x = px >= (src.x - 1) as f32 && px <= (src.x + src.w + 1) as f32;
                    let in_y = py >= (src.y - 1) as f32 && py <= (src.y + src.h + 1) as f32;
                    assert!(
                        in_x && in_y,
                        "deg={deg} dst=({x},{y},{w_},{h_}) 着色器点 ({px},{py}) 落在 unrotate 矩形 {src:?} 外"
                    );
                }
            }
        }
    }

    /// 零旋转必须原样返回（不能误改横排）。
    #[test]
    fn unrotate_rect_is_identity_when_no_rotation() {
        let orig = r(5, 7, 11, 13);
        assert_eq!(unrotate_rect(orig, 0, 48, 360), orig);
        assert_eq!(unrotate_rect(orig, 0, 0, 0), orig);
    }

    /// 竖排时宽高必须互换（这是「文字不被挤成竖条」的关键）。
    #[test]
    fn unrotate_rect_always_swaps_dimensions() {
        for deg in [90, -90] {
            let r = unrotate_rect(r(0, 0, 48, 60), deg, 48, 360);
            assert_eq!(r.w, 60, "deg={deg} 宽度应等于原高度");
            assert_eq!(r.h, 48, "deg={deg} 高度应等于原宽度");
        }
    }

    #[test]
    fn rotated_bounds_clamps_into_middle_texture() {
        // 横排：原样
        let b = rotated_bounds(r(10, 20, 30, 40), 0, 48, 360);
        assert_eq!(b, (10, 20, 40, 60));
        // 竖排：夹到中间纹理 (360 宽 x 48 高)
        let b = rotated_bounds(r(0, 0, 400, 400), 90, 48, 360);
        assert!(b.2 <= 360 && b.3 <= 48, "越界必须夹取，实际 {b:?}");
    }

    // ---- v0.4 逐字擦亮的切点 ----

    fn item(text: &str) -> TextItem {
        TextItem::new(text, 18.0, 18.0, Rgba8::WHITE, r(0, 0, 200, 18))
    }

    /// 没设擦亮时切点是 `None`（整行一个颜色）。
    ///
    /// # 这条挡的是「默认值写成 `Some(0.0)`」
    ///
    /// 若默认是 `Some(0.0)`，切点恒 0 ⇒ 走 `_` 分支 ⇒ 用 `color` 排版，
    /// **看起来完全正常**（GPU 测试也过）—— 但一旦有人把 `_` 分支改成
    /// 「什么都不画」，整首歌就全没了。这条把「没设 = None」钉在类型层面。
    #[test]
    fn karaoke_split_is_none_without_fraction() {
        assert_eq!(item("一二三").karaoke_split(), None);
    }

    /// 比例 0 ⇒ 切点 0（一个字都不亮）。
    #[test]
    fn karaoke_split_at_zero_is_zero() {
        let it = item("一二三").with_karaoke(0.0, Rgba8::BLACK);
        assert_eq!(it.karaoke_split(), Some(0));
    }

    /// 比例 1 ⇒ 切点 = 文本字节长度（整行全亮）。
    ///
    /// **必须等于 `len()` 而不是「最后一个字符的起点」**：`split_at(len)`
    /// 给出 `(全文, "")`，第二个 span 空 ⇒ 整行都用 `lit_color`。
    #[test]
    fn karaoke_split_at_one_is_full_length() {
        let it = item("一二三").with_karaoke(1.0, Rgba8::BLACK);
        let s = "一二三";
        assert_eq!(it.karaoke_split(), Some(s.len()));
    }

    /// 取整方向是 `ceil`：6 个字 × 0.5 = 3 个字 ⇒ 切在第 3 个字之前。
    ///
    /// # 为什么是 ceil 不是 floor
    ///
    /// 「刚开始唱第一个字」（比例 0.1，10 个字）时，`floor` 会给出 1 个字亮 ——
    /// 看着像是「第一个字已经完整唱完了」。`ceil` 给出 2，观感是「正在唱第一、二个字」，
    /// 与时间轴的粒度更贴。**这条测试用 3 个字 × 0.5 这种恰好整除的情形是
    /// 测不出方向的**（ceil 与 floor 同值），所以刻意取「除不尽」的比例：
    /// 7 个字 × 0.5 = 3.5 ⇒ ceil 4。
    #[test]
    fn karaoke_split_rounds_up() {
        let it = item("一二三四五六七").with_karaoke(0.5, Rgba8::BLACK);
        let s = "一二三四五六七";
        // 7 字 × 0.5 = 3.5 ⇒ ceil 4 ⇒ 切在第 5 个字（下标 4）之前
        let want: usize = s.char_indices().nth(4).unwrap().0;
        assert_eq!(it.karaoke_split(), Some(want), "7×0.5 应向上取整到 4 个字");
    }

    /// 比例被夹到 `0..=1`：负值与 >1 都不越界。
    #[test]
    fn karaoke_fraction_is_clamped() {
        assert_eq!(item("一二三").with_karaoke(-5.0, Rgba8::BLACK).karaoke_split(), Some(0));
        let full = "一二三".len();
        assert_eq!(
            item("一二三").with_karaoke(9.0, Rgba8::BLACK).karaoke_split(),
            Some(full)
        );
    }

    /// `NaN` / `inf` 一律当成「全亮」而不是「全暗」。
    ///
    /// # 失效方向必须选「全亮」
    ///
    /// 比例算错的来源（时钟跳变、时长为 0 除法）多半是**这一帧的输入坏了**。
    /// 当成全亮只是「这一帧不擦亮」，下一帧就恢复；当成全暗会让歌词整行消失，
    /// 用户看到的是「歌词没了」。两者都错，但前者可恢复、后者不可接受。
    #[test]
    fn karaoke_non_finite_fraction_falls_back_to_full() {
        let full = "一二三".len();
        assert_eq!(
            item("一二三").with_karaoke(f32::NAN, Rgba8::BLACK).karaoke_split(),
            Some(full)
        );
        assert_eq!(
            item("一二三").with_karaoke(f32::INFINITY, Rgba8::BLACK).karaoke_split(),
            Some(full)
        );
        assert_eq!(
            item("一二三")
                .with_karaoke(f32::NEG_INFINITY, Rgba8::BLACK)
                .karaoke_split(),
            Some(full)
        );
    }

    /// 空文本 ⇒ `None`（不要产出一个「切在 0」的退化对象）。
    #[test]
    fn karaoke_split_on_empty_text_is_none() {
        assert_eq!(item("").with_karaoke(0.5, Rgba8::BLACK).karaoke_split(), None);
    }

    /// 多字节字符的切点必须落在**字符边界**上（不能切碎 UTF-8）。
    ///
    /// 这条挡的是「按字节数算比例」这种错 —— 7 个中文字是 21 字节，
    /// 按字节数取整会切在半个字中间，`split_at` 直接 panic。
    #[test]
    fn karaoke_split_respects_char_boundaries() {
        let s = "日本語のテスト";
        // `日本語のテスト` 是 7 个字符（21 字节）。7 × 0.4 = 2.8 ⇒ ceil 3。
        // 若按字节数算：21 × 0.4 = 8.4 ⇒ ceil 9 —— 恰好也落在字符边界上
        // （每字 3 字节，9 是 3 的倍数），所以**必须同时断言切在第 3 个字符之前**，
        // 否则「按字节算」的实现也能过。
        let it = item(s).with_karaoke(0.4, Rgba8::BLACK);
        let byte = it.karaoke_split().unwrap();
        assert!(s.is_char_boundary(byte), "切点 {byte} 不在字符边界上");
        assert_eq!(byte, 9, "7 字 × 0.4 应向上取整到 3 个字 ⇒ 第 3 个字符的字节偏移 9");
        assert_eq!(byte, s.char_indices().nth(3).unwrap().0);
        // 反证：按字节数取整会是 9 —— 与按字数取整恰好同值，
        // 所以换一个比例让两者分开：0.5 ⇒ 7 字取 4（字节 12）；21 字节取 11（不在边界）。
        let it = item(s).with_karaoke(0.5, Rgba8::BLACK);
        assert_eq!(it.karaoke_split(), Some(12), "7 字 × 0.5 = 3.5 ⇒ ceil 4 个字 ⇒ 字节 12");
    }

    // ---- L5：真实词段 / 字形级进度 / 微动效 / 自动对比度 ----

    fn four_char_spans() -> Vec<LyricWordSpan> {
        vec![
            LyricWordSpan::new(0, 2, 1000.0, 2000.0),
            LyricWordSpan::new(2, 4, 3000.0, 4000.0),
        ]
    }

    #[test]
    fn l5_new_fields_default_to_off() {
        let plain = item("abcd");
        assert_eq!(plain.word_spans, None);
        assert_eq!(plain.playhead_ms, 0.0);
        assert_eq!(plain.lyric_effect, None);
        assert!(!plain.has_word_spans());
        assert!(!plain.has_karaoke());
        assert!(!plain.needs_wipe_chars());
    }

    /// 硬切切点按真实词段起止推进：每段的段内进度由段时长线性决定，
    /// 绝不再用「整行字数 × 单一比例」。
    #[test]
    fn l5_karaoke_split_follows_word_span_timing() {
        assert_eq!(
            item("abcd").with_word_spans(four_char_spans(), 500.0).karaoke_split(),
            Some(0)
        );
        assert_eq!(
            item("abcd").with_word_spans(four_char_spans(), 1500.0).karaoke_split(),
            Some(1)
        );
        assert_eq!(
            item("abcd").with_word_spans(four_char_spans(), 1750.0).karaoke_split(),
            Some(2)
        );
        // 词间空档（第一段已完、第二段未开始）停在第一段末尾
        assert_eq!(
            item("abcd").with_word_spans(four_char_spans(), 2500.0).karaoke_split(),
            Some(2)
        );
        assert_eq!(
            item("abcd").with_word_spans(four_char_spans(), 3500.0).karaoke_split(),
            Some(3)
        );
        // 3750ms：第 4 个字已开始（progress 0.5 > 0），整字硬切口径下点亮 4 个字
        // （与旧 `ceil(字数 × 比例)` 一致）
        assert_eq!(
            item("abcd").with_word_spans(four_char_spans(), 3750.0).karaoke_split(),
            Some(4)
        );
        assert_eq!(
            item("abcd").with_word_spans(four_char_spans(), 5000.0).karaoke_split(),
            Some(4)
        );
        // 非有限播放位置 ⇒ 全亮（AF eval 口径）
        assert_eq!(
            item("abcd")
                .with_word_spans(four_char_spans(), f64::NAN)
                .karaoke_split(),
            Some(4)
        );
    }

    #[test]
    fn l5_word_spans_take_precedence_over_lit_fraction() {
        let it = item("abcd")
            .with_karaoke(0.0, Rgba8::BLACK)
            .with_word_spans(four_char_spans(), 3500.0);
        assert_eq!(it.karaoke_split(), Some(3), "word spans 优先于整行比例");
        // 空词段 = 没有逐字信息：回退旧比例路径
        let it = item("abcd")
            .with_karaoke(0.5, Rgba8::BLACK)
            .with_word_spans(Vec::new(), 0.0);
        assert_eq!(it.word_spans, None);
        assert_eq!(it.karaoke_split(), Some(2));
        assert!(it.has_karaoke());
        // 旧路径逐字行为不变
        assert_eq!(item("abcd").with_karaoke(0.25, Rgba8::BLACK).karaoke_split(), Some(1));
    }

    #[test]
    fn l5_karaoke_split_maps_logical_chars_to_bytes() {
        // 文本含 \n：逻辑字符 "abcd"；点亮前 3 个字后，切点在第 4 个逻辑字 'd'（"a\nbc" = 4 字节）
        let it = item("a\nbcd").with_word_spans(four_char_spans(), 3500.0);
        let byte = it.karaoke_split().unwrap();
        assert_eq!(byte, 4);
        assert!("a\nbcd".is_char_boundary(byte));
        // 多字节汉字：第 2 个字（'世'）的字节偏移 6
        let spans = vec![
            LyricWordSpan::new(0, 2, 0.0, 100.0),
            LyricWordSpan::new(2, 4, 100.0, 200.0),
        ];
        let it = item("你好世界").with_word_spans(spans, 100.0);
        assert_eq!(it.karaoke_split(), Some(6));
        assert!("你好世界".is_char_boundary(6));
    }

    #[test]
    fn l5_has_karaoke_and_needs_wipe_chars_gate_new_paths() {
        assert!(
            item("abcd")
                .with_karaoke(0.5, Rgba8::WHITE)
                .with_karaoke_soft(0.1)
                .needs_wipe_chars()
        );
        let effect = LyricEffectConfig::default();
        // 逐字微动效需要「词段 + 效果」同时成立；缺一都不启用
        assert!(!item("abcd").with_lyric_effect(effect).needs_wipe_chars());
        assert!(
            !item("abcd")
                .with_word_spans(four_char_spans(), 1500.0)
                .needs_wipe_chars()
        );
        let on = item("abcd")
            .with_word_spans(four_char_spans(), 1500.0)
            .with_lyric_effect(effect);
        assert!(on.needs_wipe_chars());
        assert!(on.has_word_spans());
        // without 回到关闭，逐字擦亮仍不受影响
        let off = on.without_lyric_effect();
        assert_eq!(off.lyric_effect, None);
        assert!(!off.needs_wipe_chars());
        assert!(off.has_karaoke());
    }

    /// 自动对比度应用点：`with_resolved_lyric_colors` 写入 `color = base`、
    /// `lit_color = highlight`，高亮对槽背景 ≥ 4.5:1。
    #[test]
    fn l5_lyric_colors_application_points() {
        let input = LyricColorInput {
            surface: Rgba8::rgb(0x1B, 0x1B, 0x1F),
            foreground: Rgba8::WHITE,
            accent: Rgba8::rgb(0x20, 0x20, 0x20),
            muted: Rgba8::rgb(0xB0, 0xB0, 0xB0),
            dark: true,
        };
        let it = item("abcd").with_resolved_lyric_colors(&input, true, false);
        assert_eq!(it.color, input.muted);
        assert_eq!(it.lit_color, Rgba8::rgb(144, 144, 144));
        assert!(crate::lyric_view::contrast_ratio(it.lit_color, input.surface) >= 4.5);

        let it = item("abcd").with_lyric_colors(LyricColors {
            highlight: Rgba8::rgb(1, 2, 3),
            base: Rgba8::rgb(4, 5, 6),
            glow: Rgba8::WHITE,
        });
        assert_eq!(it.lit_color, Rgba8::rgb(1, 2, 3));
        assert_eq!(it.color, Rgba8::rgb(4, 5, 6));
    }

    #[test]
    fn l5_logical_char_byte_offset_helper() {
        assert_eq!(logical_char_byte_offset("abcd", 0), 0);
        assert_eq!(logical_char_byte_offset("abcd", 2), 2);
        assert_eq!(logical_char_byte_offset("abcd", 9), 4);
        assert_eq!(logical_char_byte_offset("a\nbc", 2), 3);
        assert_eq!(logical_char_byte_offset("你好", 1), 3);
    }

    // ---- batch 3：软逐字擦亮 / 连续对齐 ----

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.05
    }

    /// 新字段默认必须是「关」：否则所有既有文字项都会被改道到软路径。
    /// 同时钉住清洗规则：非有限/负值 → 0（旧硬切），其余夹到 1.0。
    #[test]
    fn soft_karaoke_is_off_by_default_and_clamps() {
        let plain = item("一二三");
        assert_eq!(plain.karaoke_soft_em, 0.0);
        assert_eq!(plain.align_ratio, None);

        assert_eq!(item("x").with_karaoke_soft(0.1).karaoke_soft_em, 0.1);
        assert_eq!(item("x").with_karaoke_soft(0.0).karaoke_soft_em, 0.0);
        assert_eq!(item("x").with_karaoke_soft(-0.3).karaoke_soft_em, 0.0);
        assert_eq!(item("x").with_karaoke_soft(2.0).karaoke_soft_em, 1.0);
        assert_eq!(item("x").with_karaoke_soft(f32::NAN).karaoke_soft_em, 0.0);
        assert_eq!(item("x").with_karaoke_soft(f32::INFINITY).karaoke_soft_em, 0.0);
        assert_eq!(item("x").with_karaoke_soft(f32::NEG_INFINITY).karaoke_soft_em, 0.0);

        // 两个 builder 互不覆盖，且调用顺序无关。
        let a = item("一二三").with_karaoke_soft(0.1).with_karaoke(0.5, Rgba8::BLACK);
        let b = item("一二三").with_karaoke(0.5, Rgba8::BLACK).with_karaoke_soft(0.1);
        assert_eq!(a, b);
        assert_eq!(a.lit_fraction, Some(0.5));
        assert_eq!(a.karaoke_soft_em, 0.1);
        // 硬切切点完全没被新字段改掉。
        assert_eq!(a.karaoke_split(), b.karaoke_split());
    }

    /// 缓存键的软模式桶：0 = 硬切/不软；软模式按 1/1000 em 量化。
    #[test]
    fn soft_feather_bucket_is_zero_for_hard_and_quantized_for_soft() {
        assert_eq!(soft_feather_bucket(0.0), 0);
        assert_eq!(soft_feather_bucket(-1.0), 0);
        assert_eq!(soft_feather_bucket(f32::NAN), 0);
        assert_eq!(soft_feather_bucket(f32::INFINITY), 0);
        assert_eq!(soft_feather_bucket(0.1), 100);
        assert_eq!(soft_feather_bucket(1.0), 1000);
        assert_eq!(soft_feather_bucket(5.0), 1000);
        // 0.100 与 0.1001 落同一桶；0.1 与 0.2 必须不同桶。
        assert_eq!(soft_feather_bucket(0.100), soft_feather_bucket(0.1001));
        assert_ne!(soft_feather_bucket(0.1), soft_feather_bucket(0.2));
    }

    /// 光标按**字符下标**走：字符宽度不等长时，不能退化成按宽度比例。
    #[test]
    fn soft_cursor_advances_by_character_index_not_width() {
        // 宽度刻意不均匀：10 / 20 / 15（总宽 45）。
        let wipe = [
            WipeChar { start: 0.0, len: 10.0 },
            WipeChar { start: 10.0, len: 20.0 },
            WipeChar { start: 30.0, len: 15.0 },
        ];
        let cur = |p: f32| soft_cursor(&wipe, p).unwrap();
        assert!(near(cur(0.0), 0.0));
        // progress 1/3 ⇒ exact = 1.0 ⇒ 第 1 个字符开头 = 10（按宽度会是 15）。
        assert!(near(cur(1.0 / 3.0), 10.0));
        // progress 0.5 ⇒ exact = 1.5 ⇒ 第 1 个字符中点 = 10 + 0.5×20 = 20（按宽度是 22.5）。
        assert!(near(cur(0.5), 20.0), "实际 {}", cur(0.5));
        assert!(near(cur(2.0 / 3.0), 30.0));
        // progress 5/6 ⇒ exact = 2.5 ⇒ 30 + 0.5×15 = 37.5。
        assert!(near(cur(5.0 / 6.0), 37.5));
        assert!(near(cur(1.0), 45.0));
        assert_eq!(soft_cursor(&[], 0.5), None);
    }

    /// 过渡带的混色：带外整块纯色、带内每列按 `t=(center−cursor)/band+0.5`
    /// 插值（含 alpha），相邻同色列合并、总覆盖不丢不重。
    #[test]
    fn wipe_segments_interpolate_the_band_and_merge_the_tails() {
        let lit = Rgba8::rgb(0, 0, 255);
        let rest = Rgba8::rgb(255, 0, 0);
        // 可见列 40..60，光标 50，带 2px ⇒ 带 [49, 51]。
        // 像素中心 p+0.5：p=48 → t=0；p=49 → t=0.25；p=50 → t=0.75；p=51 → t=1。
        let segs = wipe_segments(40, 60, 50.0, 2.0, lit, rest);
        assert_eq!(
            segs.len(),
            4,
            "应为：纯 lit 段 + 两列中间色 + 纯 rest 段，实际 {segs:?}"
        );
        assert_eq!(segs[0], (40, 49, lit), "光标左侧带外必须整段纯 lit");
        assert_eq!(segs[3], (51, 60, rest), "光标右侧带外必须整段纯 rest");
        // 中间两列必须既不是 lit 也不是 rest，且朝 rest 方向单调变化。
        let c1 = segs[1].2;
        let c2 = segs[2].2;
        assert_ne!(c1, lit);
        assert_ne!(c1, rest);
        assert_ne!(c2, lit);
        assert_ne!(c2, rest);
        assert_ne!(c1, c2, "不同 t 的量化色应不同（否则应被合并）");
        assert_eq!((segs[1].0, segs[1].1), (49, 50));
        assert_eq!((segs[2].0, segs[2].1), (50, 51));
        assert!(c1.r > 0 && c1.r < c2.r && c2.r < 255, "R 应随 t 增大：{c1:?} / {c2:?}");
        assert!(c1.b > c2.b && c2.b > 0, "B 应随 t 减小：{c1:?} / {c2:?}");
        // 总覆盖不丢不重。
        let total: i32 = segs.iter().map(|s| s.1 - s.0).sum();
        assert_eq!(total, 20);
        assert!(segs.windows(2).all(|w| w[0].1 == w[1].0), "区段必须首尾相接");

        // 空区间不产出。
        assert!(wipe_segments(10, 10, 5.0, 2.0, lit, rest).is_empty());
        // 光标离可见区很远：整段单色，没有过渡列。
        assert_eq!(wipe_segments(0, 10, 100.0, 2.0, lit, rest), vec![(0, 10, lit)]);
        assert_eq!(wipe_segments(0, 10, -100.0, 2.0, lit, rest), vec![(0, 10, rest)]);
        // alpha 也一起插值（半亮不能比全亮更实）。
        let half = wipe_segments(0, 1, 0.5, 1.0, Rgba8::rgba(0, 0, 255, 100), Rgba8::rgba(255, 0, 0, 255))[0].2;
        assert_eq!(half.a, 178, "alpha 应插到 100..255 的中间，实际 {}", half.a);
    }

    /// 软擦亮只在流动轴上收窄：横排裁 x、竖排裁 y。
    #[test]
    fn clip_flow_bounds_only_narrows_the_flow_axis() {
        let bounds = (10, 20, 90, 70);
        assert_eq!(clip_flow_bounds(bounds, false, Some((30, 45))), Some((30, 20, 45, 70)));
        assert_eq!(clip_flow_bounds(bounds, true, Some((30, 45))), Some((10, 30, 90, 45)));
        assert_eq!(clip_flow_bounds(bounds, false, None), Some(bounds));
        // 收窄为空返回 None；只越出一侧时另一侧保持原界。
        assert_eq!(clip_flow_bounds(bounds, false, Some((0, 5))), None);
        assert_eq!(clip_flow_bounds(bounds, true, Some((80, 100))), None);
        assert_eq!(clip_flow_bounds(bounds, false, Some((80, 200))), Some((80, 20, 90, 70)));
    }

    /// `align_ratio` 的语义：非滚动时 `rect.x + slack * ratio`；滚动时忽略对齐。
    #[test]
    fn align_ratio_controls_effective_left_and_scroll_ignores_it() {
        let rect = r(10, 0, 100, 20);
        let make = |ratio: Option<f32>, scroll: f32, vertical: bool| PreparedArea {
            buffer: unreachable_buffer(),
            measured_w: 60.0,
            item_rect: rect,
            clip_rect: None,
            align: TextAlign::Center,
            align_ratio: ratio,
            color: Rgba8::WHITE,
            scroll_px: scroll,
            vertical,
            column_offset: 0.0,
            rotation_deg: 0,
            clip_flow: None,
            subpixel: (0.0, 0.0),
        };
        // slack = 100 - 60 = 40。
        assert!((make(Some(0.0), 0.0, false).left() - 10.0).abs() < 0.01, "0.0 = 左");
        assert!(
            (make(Some(0.25), 0.0, false).left() - 20.0).abs() < 0.01,
            "0.25 = 过四分之一"
        );
        assert!((make(Some(0.5), 0.0, false).left() - 30.0).abs() < 0.01, "0.5 = 居中");
        assert!((make(Some(1.0), 0.0, false).left() - 50.0).abs() < 0.01, "1.0 = 右");
        // None = 旧的枚举对齐（Center → 0.5），与旧公式逐位一致。
        assert!((make(None, 0.0, false).left() - 30.0).abs() < 0.01);
        // 越界的 ratio 被夹住；非有限值不产 NaN。
        assert!((make(Some(5.0), 0.0, false).left() - 50.0).abs() < 0.01);
        assert!((make(Some(-5.0), 0.0, false).left() - 10.0).abs() < 0.01);
        assert!((make(Some(f32::NAN), 0.0, false).left() - 30.0).abs() < 0.01);
        // 滚动时忽略对齐（包括 ratio）：从 rect.x - scroll 开始。
        assert!((make(Some(1.0), 40.0, false).left() - (-30.0)).abs() < 0.01);
        assert!((make(Some(0.0), 40.0, false).left() - (-30.0)).abs() < 0.01);
        assert!((make(Some(0.0), 40.0, false).top() - 0.0).abs() < 0.01);
        // 竖排滚动只动 y：left 仍按 ratio 对 x 对齐。
        assert!((make(Some(0.5), 40.0, true).left() - 30.0).abs() < 0.01);
        assert!((make(Some(0.5), 40.0, true).top() - (-40.0)).abs() < 0.01);
    }

    /// 亚像素位移只改最终 `left()` / `top()`，不改 rect / 对齐 / 裁剪。
    #[test]
    fn subpixel_offset_shifts_left_and_top_but_keeps_rect_and_clip() {
        let rect = r(10, 20, 100, 20);
        let mut area = PreparedArea {
            buffer: unreachable_buffer(),
            measured_w: 60.0,
            item_rect: rect,
            clip_rect: Some(rect),
            align: TextAlign::Center,
            align_ratio: None,
            color: Rgba8::WHITE,
            scroll_px: 0.0,
            vertical: false,
            column_offset: 0.0,
            rotation_deg: 0,
            clip_flow: None,
            subpixel: (0.25, -0.5),
        };
        assert!((area.left() - 30.25).abs() < 1e-4);
        assert!((area.top() - 19.5).abs() < 1e-4);
        assert_eq!(area.item_rect, rect);
        assert_eq!(area.clip_rect, Some(rect));
        area.vertical = true;
        assert!((area.left() - 30.25).abs() < 1e-4);
        assert!((area.top() - 19.5).abs() < 1e-4);
    }

    /// `with_subpixel_offset` 清洗非有限值，并把每轴限制在 ±1px。
    #[test]
    fn with_subpixel_offset_sanitizes_and_clamps() {
        assert_eq!(item("x").subpixel_offset, (0.0, 0.0));
        assert_eq!(item("x").with_subpixel_offset(0.3, -0.4).subpixel_offset, (0.3, -0.4));
        assert_eq!(item("x").with_subpixel_offset(9.0, -9.0).subpixel_offset, (1.0, -1.0));
        assert_eq!(
            item("x").with_subpixel_offset(f32::NAN, f32::INFINITY).subpixel_offset,
            (0.0, 0.0)
        );
    }

    #[test]
    fn with_align_ratio_clamps_and_handles_non_finite() {
        assert_eq!(item("x").with_align_ratio(0.25).align_ratio, Some(0.25));
        assert_eq!(item("x").with_align_ratio(-2.0).align_ratio, Some(0.0));
        assert_eq!(item("x").with_align_ratio(2.0).align_ratio, Some(1.0));
        assert_eq!(item("x").with_align_ratio(f32::NAN).align_ratio, Some(0.5));
        assert_eq!(item("x").with_align_ratio(f32::INFINITY).align_ratio, Some(1.0));
        assert_eq!(item("x").with_align_ratio(f32::NEG_INFINITY).align_ratio, Some(0.0));
        // 不影响旧的枚举字段。
        let t = item("x").with_align(TextAlign::End).with_align_ratio(0.25);
        assert_eq!(t.align, TextAlign::End);
        assert_eq!(t.align_ratio, Some(0.25));
    }

    /// 缓存键：软模式 / 硬擦亮 / 普通文字互不混淆；不同羽化桶也不同。
    #[test]
    fn layout_key_distinguishes_soft_mode_and_feather_bucket() {
        let base = LayoutKey {
            text: "x".into(),
            font_px_bits: 20.0f32.to_bits(),
            line_px_bits: 24.0f32.to_bits(),
            max_w: 100,
            align: 0,
            single_line: false,
            vertical: false,
            soft_feather: 0,
            needs_wipe: false,
            lit_split: 0,
            lit_colors: 0,
            weight_key: Weight::NORMAL.0,
        };
        let hard = LayoutKey {
            lit_split: 1,
            lit_colors: pack_colors(Rgba8::WHITE, Rgba8::BLACK),
            ..base.clone()
        };
        let soft = LayoutKey {
            soft_feather: soft_feather_bucket(0.1),
            ..base.clone()
        };
        let soft_fat = LayoutKey {
            soft_feather: soft_feather_bucket(0.3),
            ..base.clone()
        };
        assert_ne!(base, hard);
        assert_ne!(base, soft);
        assert_ne!(hard, soft);
        assert_ne!(soft, soft_fat);
    }

    /// 缓存键必须区分**同一整数桶里**的不同字号。
    ///
    /// # 这条挡的是什么
    ///
    /// 行切换把新当前行字号从 18 连续插到 20；旧键 `font_px: u32` 把
    /// 19.35 / 19.7 / 19.9 / 19.98 全归进「19」桶 ⇒ 后半段一直复用
    /// 19.35px 排出的字形，结算时才换成 20px ⇒ 肉眼「咯噔」一下。
    /// GPU 层对照（同一 `GpuContext` 连渲三帧）见
    /// `tests/fractional_font_cache.rs`；这里钉键本身。
    ///
    /// 证伪：把键字段改回 `as u32` ⇒ 19.35 与 19.7 得到同一个键，
    /// 下面对 `assert_ne!` 即红。
    #[test]
    fn layout_key_keeps_fractional_font_sizes_distinct() {
        let base = LayoutKey {
            text: "下一行歌词".into(),
            font_px_bits: 19.35f32.to_bits(),
            line_px_bits: 24.1875f32.to_bits(),
            max_w: 316,
            align: 0,
            single_line: true,
            vertical: false,
            soft_feather: 0,
            needs_wipe: false,
            lit_split: 0,
            lit_colors: 0,
            weight_key: Weight::NORMAL.0,
        };
        let later = LayoutKey {
            font_px_bits: 19.7f32.to_bits(),
            ..base.clone()
        };
        let line = LayoutKey {
            line_px_bits: 24.625f32.to_bits(),
            ..base.clone()
        };
        assert_ne!(base, later, "19.35px 与 19.7px 是两次不同的 shaping，不许共用缓存");
        assert_ne!(base, line, "行高不同也不许共用缓存");
    }

    /// 没有字形簇的字符（空格等）的兜底：在相邻簇边界之间按字符均分。
    ///
    /// cosmic-text 0.19 的 Apple/等线 shaping 目前连空格也会产出一个
    /// **有步进宽度的空字形簇**，所以真实 `"A B"` 走的是簇位置那条路；
    /// 但别的字体/版本/被 shaping 丢掉的空白不保证有簇，兜底必须可用，
    /// 所以这里直接对 `fill_gap_slots` 做合成测试。
    #[test]
    fn wipe_gap_fallback_splits_advance_between_cluster_boundaries() {
        let mut slots: Vec<Option<WipeChar>> = vec![None; 5];
        slots[0] = Some(WipeChar { start: 0.0, len: 10.0 });
        slots[4] = Some(WipeChar { start: 40.0, len: 10.0 });
        // 3 个没有字形的字符夹在 A 的末端 10 与 B 的起点 40 之间 ⇒ 每个 10。
        fill_gap_slots(&mut slots, 0, 1, 4, 10.0, 40.0);
        assert_eq!(slots[1], Some(WipeChar { start: 10.0, len: 10.0 }));
        assert_eq!(slots[2], Some(WipeChar { start: 20.0, len: 10.0 }));
        assert_eq!(slots[3], Some(WipeChar { start: 30.0, len: 10.0 }));
        // 已经认领的槽不许被后面的 gap 覆盖。
        fill_gap_slots(&mut slots, 0, 0, 5, 0.0, 100.0);
        assert_eq!(slots[0], Some(WipeChar { start: 0.0, len: 10.0 }));
        assert_eq!(slots[4], Some(WipeChar { start: 40.0, len: 10.0 }));
        // 零宽（左右边界相同）也要把所有槽填满，不留洞。
        let mut zero: Vec<Option<WipeChar>> = vec![None; 2];
        fill_gap_slots(&mut zero, 0, 0, 2, 7.0, 7.0);
        assert_eq!(zero[0], Some(WipeChar { start: 7.0, len: 0.0 }));
        assert_eq!(zero[1], Some(WipeChar { start: 7.0, len: 0.0 }));
        // 越界的槽直接忽略，不 panic。
        let mut short: Vec<Option<WipeChar>> = vec![None; 1];
        fill_gap_slots(&mut short, 0, 0, 3, 0.0, 9.0);
        assert_eq!(short[0], Some(WipeChar { start: 0.0, len: 3.0 }));
    }

    /// 横排混排（含空格）：逐字符几何必须来自真实 shaping 的簇位置
    /// （`glyph.x` + 簇宽；`glyph.start..end` 按字符映射）。
    #[test]
    fn wipe_geometry_on_mixed_text_uses_real_cluster_positions() {
        let mut fs = cosmic_text::FontSystem::new();
        let text = "A B中";
        let mut buffer = Buffer::new(&mut fs, Metrics::new(24.0, 30.0));
        buffer.set_size(Some(1000.0), Some(30.0));
        buffer.set_text(text, &attrs_for(text, Weight::NORMAL), Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut fs, false);
        let wipe = build_wipe_chars(&buffer, text, false);
        assert_eq!(wipe.len(), 4, "A / 空格 / B / 中 四个字符");

        let glyphs: Vec<(f32, f32)> = buffer
            .layout_runs()
            .flat_map(|r| r.glyphs.iter().map(|g| (g.x, g.w)).collect::<Vec<_>>())
            .collect();
        // 0.19 的 shaping 连空格也给出带步进宽度的字形簇（4 个字形 = 4 个字符）。
        // 若哪天某个字体/版本不再给空格簇，wipe 的长度仍是 4，只是空格槽改走
        // `fill_gap_slots` 的兜底 —— 下面按「字符槽 = 覆盖该字符的簇」来断言。
        let mut covered: Vec<Vec<(f32, f32)>> = vec![Vec::new(); 4];
        for run in buffer.layout_runs() {
            let line = run.text;
            for g in run.glyphs.iter() {
                let mut b = g.start.min(line.len());
                while b > 0 && !line.is_char_boundary(b) {
                    b -= 1;
                }
                let cs = line[..b].chars().count();
                let mut e = g.end.max(g.start).min(line.len());
                while e > 0 && !line.is_char_boundary(e) {
                    e -= 1;
                }
                let ce = line[..e].chars().count().max(cs);
                for slot in covered.iter_mut().take(ce.min(4)).skip(cs) {
                    slot.push((g.x, g.w));
                }
            }
        }
        for (i, c) in covered.iter().enumerate() {
            if let Some(&(x, w)) = c.first() {
                // 有簇的字符：wipe 必须落在该簇的 [x, x+w] 内（单字符簇就从 x 开始）。
                assert!(
                    wipe[i].start >= x - 0.05 && wipe[i].start <= x + w + 0.05,
                    "第 {i} 个字符应落在其簇 [{x}, {}] 内，实际 {:?}",
                    x + w,
                    wipe[i]
                );
                if c.len() == 1 {
                    // "A B中" 每个簇只覆盖一个字符 ⇒ 起点必须正好是 cluster x。
                    assert!(
                        near(wipe[i].start, x) && near(wipe[i].len, w),
                        "第 {i} 个字符必须用簇位置 ({x}, {w})，实际 {:?}",
                        wipe[i]
                    );
                }
                assert!(wipe[i].len > 0.0, "第 {i} 个字符应有正宽度，实际 {:?}", wipe[i]);
            } else {
                // 没有簇：兜底也必须给正宽（在相邻簇边界之间按字符均分）。
                assert!(
                    wipe[i].len > 0.0,
                    "无簇的第 {i} 个字符必须由兜底给出正宽，实际 {:?}",
                    wipe[i]
                );
            }
        }
        // 四个字符的区间必须首尾相接、覆盖整行（A 的起点 = 0，中 的末端 = 总宽）。
        assert!(near(wipe[0].start, 0.0));
        for i in 1..4 {
            assert!(
                near(wipe[i].start, wipe[i - 1].end()),
                "字符 {i} 与上一个字符之间不能跳变"
            );
        }
        assert!(near(wipe[3].end(), glyphs.last().unwrap().0 + glyphs.last().unwrap().1));

        // progress = 0.5 × 4 字 = 第 2 个字符（B）的开头。
        let cursor = soft_cursor(&wipe, 0.5).unwrap();
        assert!(
            near(cursor, wipe[2].start),
            "cursor 应落在第 3 个字符（B）的起点，实际 {cursor}"
        );
    }

    /// 中英混排按字符下标推进：`iiii中` 的 0.8 落在「中」的开头，而不是总宽 80%。
    #[test]
    fn mixed_width_text_wipe_cursor_is_character_based_not_width_based() {
        let mut fs = cosmic_text::FontSystem::new();
        let text = "iiii中";
        let mut buffer = Buffer::new(&mut fs, Metrics::new(28.0, 34.0));
        buffer.set_size(Some(1000.0), Some(34.0));
        buffer.set_text(text, &attrs_for(text, Weight::NORMAL), Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut fs, false);
        let wipe = build_wipe_chars(&buffer, text, false);
        assert_eq!(wipe.len(), 5);
        let (zhong_x, zhong_w) = buffer
            .layout_runs()
            .flat_map(|r| r.glyphs.iter().map(|g| (g.x, g.w)).collect::<Vec<_>>())
            .last()
            .expect("至少一个字形");
        assert!(
            near(wipe[4].start, zhong_x),
            "中 应从真实字形 x={zhong_x} 开始，实际 {}",
            wipe[4].start
        );
        assert!(near(wipe[4].len, zhong_w));

        // progress = 0.8 ⇒ exact = 4.0 ⇒ 第 4 个字符（中）的开头。
        let by_char = soft_cursor(&wipe, 0.8).unwrap();
        assert!(
            near(by_char, zhong_x),
            "按字符下标：光标应在中字开头 {zhong_x}，实际 {by_char}"
        );
        // 对照：按总宽 0.8 会落在中字内部，明显更靠右。
        let total_w = wipe.last().unwrap().end();
        let by_width = total_w * 0.8;
        assert!(
            by_width - by_char > 2.0,
            "测试前提：'iiii中' 的宽度比例光标({by_width}) 应与字符下标光标({by_char}) 差 >2px"
        );
    }

    /// 竖排：逐字符几何是每字的行盒（y 方向），光标沿 y 走。
    #[test]
    fn vertical_wipe_geometry_uses_line_boxes_down_the_column() {
        let mut fs = cosmic_text::FontSystem::new();
        let text = "一二三";
        let mut buffer = Buffer::new(&mut fs, Metrics::new(20.0, 20.0));
        buffer.set_size(Some(21.0), None);
        buffer.set_wrap(cosmic_text::Wrap::None);
        buffer.set_text("一\n二\n三", &attrs_for(text, Weight::NORMAL), Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut fs, false);
        let runs: Vec<(f32, f32)> = buffer.layout_runs().map(|r| (r.line_top, r.line_height)).collect();
        assert_eq!(runs.len(), 3, "竖排一字一行");
        let wipe = build_wipe_chars(&buffer, text, true);
        assert_eq!(wipe.len(), 3);
        for (i, &(top, h)) in runs.iter().enumerate() {
            assert!(
                near(wipe[i].start, top),
                "第 {i} 个字应从 line_top={top} 开始，实际 {}",
                wipe[i].start
            );
            assert!(
                near(wipe[i].len, h),
                "第 {i} 个字区间应等于 line_height={h}，实际 {}",
                wipe[i].len
            );
        }
        // progress 0.5 × 3 字 ⇒ 第 1 个字（二）中点。
        let mid = runs[1].0 + 0.5 * runs[1].1;
        let cursor = soft_cursor(&wipe, 0.5).unwrap();
        assert!(near(cursor, mid), "竖排光标应在第二字行盒中点 {mid}，实际 {cursor}");
        // 与宽度无关：任何 progress 的光标都落在列高之内。
        for p in [0.0, 0.1, 0.25, 0.5, 0.75, 0.9, 1.0] {
            let c = soft_cursor(&wipe, p).unwrap();
            assert!(c >= runs[0].0 - 0.01 && c <= runs[2].0 + runs[2].1 + 0.01);
        }
    }
}
