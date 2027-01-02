// SPDX-License-Identifier: GPL-3.0-only
// 源自/改编自 af-desktop/AF-Desktop commit `4551aff` 的 `crates/af-widgets/src/lyric_view.rs`
// （弹簧积分公式另参考同 commit 的 `crates/af-motion/src/lib.rs`，对比度公式参考
// `crates/af-skin/src/hct.rs`）。原实现版权归 AF-Desktop 原作者所有（GPL-3.0-only）。
//
// 本文件是**纯算法移植**：不依赖 GPUI / AF 任何类型，也不搬 AF 的 `GlyphSprite` /
// WGSL 图集管线、`af_skin` / `af_motion` 的 DIP 体系、桌面多行卡片与滚轮浏览。
// 输入输出一律是 `f32` / 毫秒 / 字符下标等基础类型，可直接单测。
//!
//! # 内容
//!
//! 1. 词段映射与字形进度（`build_word_spans` / `eval_glyph_progress` / `playhead_x`）
//! 2. 普通 LRC 超长行慢滚（`plain_lrc_scroll_progress`：头尾各 12% 停顿 + smoothstep）
//! 3. 二阶阻尼弹簧与水平滚动（`Spring` / `HorizontalScroll`，含换行归零）
//! 4. 4 轴逐字微动效（`eval_glyph_effect`：微抬 / 微缩放 / 辉光 / 未唱失焦）
//! 5. 聚焦景深与边缘淡出（`focus_depth_targets` / `edge_fade_alpha`）
//! 6. 按需唤醒延迟（`compute_next_wake_delay_ms`）
//! 7. 歌词颜色自动对比度 ≥ 4.5（`resolve_lyric_colors`）
//! 8. 矮槽双行三级压缩（`compute_compact_row_metrics`）

use std::f32::consts::PI;

use crate::color::Rgba8;
use meowody_core::Rect;

// ---- 常量（与 AF 默认值一致）----

/// 按需唤醒延迟下限（ms）。
pub const MIN_WAKE_DELAY_MS: u32 = 16;
/// 按需唤醒延迟上限（ms）。
pub const MAX_WAKE_DELAY_MS: u32 = 60_000;
/// 弹簧位置 / 速度收敛容差。
pub const DEFAULT_EPSILON: f32 = 1e-3;
/// 字形最大缩放（与 AF `MAX_GLYPH_SCALE` 一致）。
pub const MAX_GLYPH_SCALE: f32 = 1.25;
/// 逐字水平滚动的默认唱头锚点比例（0.65，夹到 0.5..=0.8）。
pub const DEFAULT_HORIZONTAL_ANCHOR_RATIO: f32 = 0.65;

const MAX_STEP_DT_S: f32 = 10.0;
const MAX_SUBSTEP_DT_S: f32 = 1.0 / 240.0;

/// AF 任务栏滚动弹簧默认参数（165 / 25.5）。
pub const DEFAULT_TASKBAR_SCROLL_SPEC: SpringSpec = SpringSpec::new(165.0, 25.5, 1.0);
/// AF 水平滚动弹簧默认参数（140 / 24）。
pub const DEFAULT_TASKBAR_HORIZONTAL_SPEC: SpringSpec = SpringSpec::new(140.0, 24.0, 1.0);

// =====================================================================
// 1. 词段 / 字形进度
// =====================================================================

/// 调用方提供的一段逐字时间（对应上游 `Word { text, start, end }` 的纯数据形式）。
///
/// 时间单位毫秒（绝对播放位置）；`text` 是这一段覆盖的真实文本。
#[derive(Debug, Clone, PartialEq)]
pub struct LyricWordInput {
    pub text: String,
    pub start_ms: f64,
    pub end_ms: f64,
}

impl LyricWordInput {
    pub fn new(text: impl Into<String>, start_ms: f64, end_ms: f64) -> Self {
        Self {
            text: text.into(),
            start_ms,
            end_ms,
        }
    }
}

/// 一段逐字时间落在整行文本上的**字符区间** + 毫秒起止。
///
/// # 字符下标口径
///
/// 下标按「逻辑字符」计数：**不含** `\n` / `\r`（横排的换行分隔符、竖排的一字一行
/// 分隔符都不算内容）。与 `text.rs` 内部 `wipe_chars` 的索引完全一致。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LyricWordSpan {
    /// 起始字符下标（含）。
    pub char_start: usize,
    /// 结束字符下标（不含）。
    pub char_end: usize,
    /// 这一段开始（ms）。
    pub start_ms: f64,
    /// 这一段结束（ms；恒 > start_ms）。
    pub end_ms: f64,
}

impl LyricWordSpan {
    /// 构造一段（`end_ms` 至少比 `start_ms` 大 80ms，与 AF `build_word_spans` 一致；
    /// 非有限时间按 80ms 兜底，保证后续除法不产生 NaN）。
    pub fn new(char_start: usize, char_end: usize, start_ms: f64, end_ms: f64) -> Self {
        let start = if start_ms.is_finite() { start_ms } else { 0.0 };
        let end = if end_ms.is_finite() { end_ms } else { start };
        Self {
            char_start,
            char_end: char_end.max(char_start),
            start_ms: start,
            end_ms: end.max(start + 80.0),
        }
    }

    /// 持续时间（ms，恒 ≥ 80）。
    pub fn duration_ms(&self) -> f64 {
        (self.end_ms - self.start_ms).max(1.0)
    }

    /// 字符数（至少 0）。
    pub fn char_count(&self) -> usize {
        self.char_end.saturating_sub(self.char_start)
    }

    /// 某个逻辑字符是否落在本段内。
    pub fn contains(&self, char_index: usize) -> bool {
        char_index >= self.char_start && char_index < self.char_end
    }
}

/// 一行文本的「逻辑字符」（去掉 `\n` / `\r`）。
fn logical_chars(text: &str) -> Vec<char> {
    text.chars().filter(|c| *c != '\n' && *c != '\r').collect()
}

/// 把逐字输入映射为整行文本上的字符区间（AF `build_word_spans` 的字符下标版）。
///
/// 规则与 AF 相同：
/// - 空文本 / 空词表 / 空 `word.text` 跳过；
/// - 从上一个词段的结尾（游标）开始在整行里**按顺序找** `word.text`；找不到就退到游标位置；
/// - 段尾 = 起点 + 词长（夹在整行字符数内）；`end_ms >= start_ms + 80`；
/// - 游标推进到段尾，因此重复词（`hoho hoho`）不会都映射到第一个出现处。
///
/// 下游必须传与 `line_text` 一致的文本（TextItem 的 `text`），否则字符下标会错位。
/// **没有逐字信息时调用方不要调用本函数**（返回空 `Vec`，绝不估算）。
pub fn build_word_spans(line_text: &str, words: &[LyricWordInput]) -> Vec<LyricWordSpan> {
    let line = logical_chars(line_text);
    if line.is_empty() || words.is_empty() {
        return Vec::new();
    }
    let mut spans = Vec::with_capacity(words.len());
    let mut cursor = 0usize;
    for word in words {
        if !word.start_ms.is_finite() || !word.end_ms.is_finite() {
            continue;
        }
        let word_chars = logical_chars(&word.text);
        if word_chars.is_empty() || cursor >= line.len() {
            continue;
        }
        let pos = if word_chars.len() <= line.len() - cursor {
            line[cursor..]
                .windows(word_chars.len())
                .position(|window| window == word_chars.as_slice())
                .map(|offset| cursor + offset)
                .unwrap_or(cursor)
        } else {
            cursor
        };
        let end = (pos + word_chars.len()).min(line.len());
        if end > pos {
            spans.push(LyricWordSpan::new(pos, end, word.start_ms, word.end_ms));
            cursor = end;
        }
    }
    spans
}

/// 一个字形簇沿流动轴的位置（AF `ShapedGlyph` 里与进度计算有关的部分）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlyphPos {
    /// 所属逻辑字符下标。
    pub cluster: usize,
    /// 沿流动轴的起点（排版坐标）。
    pub x: f32,
    /// 步进宽度。
    pub w: f32,
}

impl GlyphPos {
    pub fn new(cluster: usize, x: f32, w: f32) -> Self {
        Self { cluster, x, w }
    }
}

fn sanitize_x(x: f32) -> f32 {
    if x.is_finite() { x } else { 0.0 }
}

/// 一个词段在流动轴上的像素区间 `[start_x, end_x)`（AF `span_x_range`）。
///
/// 起点 = 落入该段的第一个字形的 `x`；终点 = 该段最后一个字形**之后**那个字形的
/// `x`（段末没有下一个字形时用 `width`），夹在 `[start_x, width]`。
/// 段内找不到任何字形时返回 `None`。
pub fn span_x_range(width: f32, glyphs: &[GlyphPos], span: &LyricWordSpan) -> Option<(f32, f32)> {
    if !width.is_finite() || width <= 0.0 {
        return None;
    }
    let mut first_idx = None;
    let mut last_idx = None;
    for (idx, glyph) in glyphs.iter().enumerate() {
        if glyph.cluster >= span.char_start && glyph.cluster < span.char_end {
            if first_idx.is_none() {
                first_idx = Some(idx);
            }
            last_idx = Some(idx);
        }
    }
    let first = first_idx?;
    let last = last_idx?;
    let start_x = sanitize_x(glyphs[first].x).clamp(0.0, width);
    let raw_end_x = glyphs.get(last + 1).map_or(width, |next| sanitize_x(next.x));
    let end_x = raw_end_x.max(start_x).clamp(0.0, width);
    Some((start_x, end_x))
}

/// 按播放时间求唱头在流动轴上的位置（AF `playhead_x_dip`）。
///
/// - 空字形 / 空词段 / 非有限时间 / 宽度非正 ⇒ `0.0`；
/// - 播放位置在某段开始之前 ⇒ 停在**上一个已唱完段**的末端；
/// - 段内线性插值该段的 x 区间；段后 ⇒ 所有已结束段的最大末端（夹到 `[0, width]`）。
pub fn playhead_x(width: f32, glyphs: &[GlyphPos], spans: &[LyricWordSpan], playback_ms: f64) -> f32 {
    if glyphs.is_empty() || spans.is_empty() || !width.is_finite() || width <= 0.0 || !playback_ms.is_finite() {
        return 0.0;
    }
    let mut last_end_x = 0.0f32;
    for span in spans {
        if playback_ms < span.start_ms {
            return last_end_x.clamp(0.0, width);
        }
        if playback_ms <= span.end_ms {
            if let Some((start_x, end_x)) = span_x_range(width, glyphs, span) {
                let dur = span.duration_ms();
                let t = ((playback_ms - span.start_ms) / dur).clamp(0.0, 1.0) as f32;
                return (start_x + (end_x - start_x) * t).clamp(0.0, width);
            }
            return last_end_x.clamp(0.0, width);
        }
        if let Some((_, end_x)) = span_x_range(width, glyphs, span) {
            last_end_x = last_end_x.max(end_x);
        }
    }
    last_end_x.clamp(0.0, width)
}

/// 单个字形在其所属词段中的 `(glyph_progress, word_progress)`，均落在 `0.0..=1.0`
/// （AF `eval_glyph_progress` 的逐字版）。
///
/// - `spans` 为空、`playback_ms` 非有限、`width` 非正、`glyph_idx` 越界 ⇒ `(1.0, 1.0)`
///   （与 AF 一致：失效方向是整行全亮，不会让歌词看起来消失）；
/// - 字形落在某段：
///   - `playback <= start` ⇒ `(0, 0)`；`playback >= end` ⇒ `(1, 1)`；
///   - 段内：`word_p` 按段时长线性；`glyph_p` 按**段内像素宽度**线性（唱头 x 落在
///     该字形 x 区间内的比例，与字宽无关地跟随文字排布）；
///   - 段内找不到字形几何 ⇒ `(word_p, word_p)`；
/// - 字形不在任何段（词间空格等）：如果存在已结束段且其 `char_end <= cluster` 且
///   已唱完 ⇒ `(1, 1)`，否则 `(0, 0)`。
pub fn eval_glyph_progress(
    width: f32,
    glyphs: &[GlyphPos],
    glyph_idx: usize,
    spans: &[LyricWordSpan],
    playback_ms: f64,
) -> (f32, f32) {
    if spans.is_empty() || !playback_ms.is_finite() || !width.is_finite() || width <= 0.0 {
        return (1.0, 1.0);
    }
    let Some(glyph) = glyphs.get(glyph_idx) else {
        return (1.0, 1.0);
    };
    if let Some(span) = spans
        .iter()
        .find(|span| glyph.cluster >= span.char_start && glyph.cluster < span.char_end)
    {
        if playback_ms <= span.start_ms {
            return (0.0, 0.0);
        }
        if playback_ms >= span.end_ms {
            return (1.0, 1.0);
        }
        let dur = span.duration_ms();
        let word_p = ((playback_ms - span.start_ms) / dur).clamp(0.0, 1.0) as f32;
        let Some((word_x0, word_x1)) = span_x_range(width, glyphs, span) else {
            return (word_p, word_p);
        };
        let word_w = word_x1 - word_x0;
        if word_w <= 1e-3 {
            return (word_p, word_p);
        }
        let g_x0 = sanitize_x(glyph.x).clamp(word_x0, word_x1);
        let g_x1 = glyphs
            .get(glyph_idx + 1)
            .map_or(word_x1, |next| sanitize_x(next.x))
            .clamp(g_x0, word_x1);
        let g_w = g_x1 - g_x0;
        let head_x = word_x0 + word_w * word_p;
        let glyph_p = if g_w > 1e-3 {
            ((head_x - g_x0) / g_w).clamp(0.0, 1.0)
        } else if head_x >= g_x0 {
            1.0
        } else {
            0.0
        };
        return (glyph_p, word_p);
    }
    let prev_finished = spans
        .iter()
        .rev()
        .find(|span| span.char_end <= glyph.cluster)
        .is_some_and(|span| playback_ms >= span.end_ms);
    if prev_finished { (1.0, 1.0) } else { (0.0, 0.0) }
}

/// 按逐字时间求**整行唱头**在当前几何上的流动轴位置（软擦亮光标用）。
///
/// `char_ranges[i] = (start, end)` 是第 i 个逻辑字符沿流动轴的排版坐标区间
/// （对应 `text.rs` 的 `WipeChar::start` / `WipeChar::end`）。
///
/// 返回 `None` 当且仅当没有字符几何或 `spans` 为空（调用方应退回旧行为）；
/// 时间非有限时按 AF 口径视为**全亮** ⇒ 返回最后一个字符的末端。
///
/// 语义与逐字形 `eval_glyph_progress` 等价：唱头之前全亮、之后全未亮；词间空档里
/// 唱头停在上一段的末端；唱完所有段后停在所有已结束段的最大末端（尾随字符全亮）。
pub fn word_playhead_x(char_ranges: &[(f32, f32)], spans: &[LyricWordSpan], playback_ms: f64) -> Option<f32> {
    if char_ranges.is_empty() || spans.is_empty() {
        return None;
    }
    let n = char_ranges.len();
    let first_start = sanitize_x(char_ranges[0].0).max(0.0);
    let last_end = char_ranges
        .iter()
        .map(|(_, end)| sanitize_x(*end))
        .fold(first_start, f32::max);
    if !playback_ms.is_finite() {
        return Some(last_end);
    }
    let span_x = |span: &LyricWordSpan| -> Option<(f32, f32)> {
        if span.char_start >= n {
            return None;
        }
        let start_idx = span.char_start;
        let end_idx = span.char_end.min(n);
        if end_idx <= start_idx {
            return None;
        }
        let start_x = sanitize_x(char_ranges[start_idx].0);
        let end_x = sanitize_x(char_ranges[end_idx - 1].1).max(start_x);
        Some((start_x, end_x))
    };
    let mut last_end_x = first_start;
    for span in spans {
        if playback_ms < span.start_ms {
            return Some(last_end_x.clamp(first_start, last_end.max(first_start)));
        }
        if playback_ms <= span.end_ms {
            if let Some((start_x, end_x)) = span_x(span) {
                let dur = span.duration_ms();
                let t = ((playback_ms - span.start_ms) / dur).clamp(0.0, 1.0) as f32;
                return Some((start_x + (end_x - start_x) * t).clamp(first_start, last_end.max(first_start)));
            }
            return Some(last_end_x.clamp(first_start, last_end.max(first_start)));
        }
        if let Some((_, end_x)) = span_x(span) {
            last_end_x = last_end_x.max(end_x);
        }
    }
    Some(last_end_x.clamp(first_start, last_end.max(first_start)))
}

/// 每个逻辑字符的点亮比例 `0..=1`（**按字符数均分**，不依赖字宽几何）。
///
/// 硬切路径用：段内 `char_p = clamp(word_p × 段字符数 − 段内局部下标, 0..=1)`。
/// 段内进度按字符数摊开，与上游 `Lyrics::word_progress`（按字数加权）同口径；
/// 与旧行为「`ceil(字数 × 比例)` 个字整字点亮」一致：某字只要有任意进度 > 0 就点亮。
///
/// - `char_count == 0` ⇒ 空 `Vec`；
/// - `spans` 为空或时间非有限 ⇒ 全 `1.0`（与 `eval_glyph_progress` 的失效方向一致）；
/// - 段外字符：存在已结束且 `char_end <= i` 的段 ⇒ `1.0`，否则 `0.0`。
pub fn char_lit_progress_by_count(char_count: usize, spans: &[LyricWordSpan], playback_ms: f64) -> Vec<f32> {
    if char_count == 0 {
        return Vec::new();
    }
    if spans.is_empty() || !playback_ms.is_finite() {
        return vec![1.0; char_count];
    }
    let mut out = vec![0.0f32; char_count];
    for (i, slot) in out.iter_mut().enumerate() {
        if let Some(span) = spans.iter().find(|span| i >= span.char_start && i < span.char_end) {
            if playback_ms <= span.start_ms {
                *slot = 0.0;
            } else if playback_ms >= span.end_ms {
                *slot = 1.0;
            } else {
                let dur = span.duration_ms();
                let p = ((playback_ms - span.start_ms) / dur).clamp(0.0, 1.0) as f32;
                let count = span.char_count().max(1) as f32;
                let local = (i - span.char_start) as f32;
                *slot = (p * count - local).clamp(0.0, 1.0);
            }
            continue;
        }
        let prev_finished = spans
            .iter()
            .rev()
            .find(|span| span.char_end <= i)
            .is_some_and(|span| playback_ms >= span.end_ms);
        *slot = if prev_finished { 1.0 } else { 0.0 };
    }
    out
}

/// 每个逻辑字符的点亮比例 `0..=1`（**按字形几何**，对应软擦亮的逐字符光标）。
///
/// `char_ranges` 同 [`word_playhead_x`]。等价于对每个字符调用
/// [`eval_glyph_progress`] 取 `glyph_p`。
pub fn char_lit_progress(char_ranges: &[(f32, f32)], spans: &[LyricWordSpan], playback_ms: f64) -> Vec<f32> {
    let n = char_ranges.len();
    if n == 0 {
        return Vec::new();
    }
    if spans.is_empty() || !playback_ms.is_finite() {
        return vec![1.0; n];
    }
    let glyphs: Vec<GlyphPos> = char_ranges
        .iter()
        .enumerate()
        .map(|(i, (start, end))| GlyphPos {
            cluster: i,
            x: sanitize_x(*start),
            w: (sanitize_x(*end) - sanitize_x(*start)).max(0.0),
        })
        .collect();
    let width = char_ranges
        .iter()
        .map(|(_, end)| sanitize_x(*end))
        .fold(0.0f32, f32::max);
    (0..n)
        .map(|i| eval_glyph_progress(width, &glyphs, i, spans, playback_ms).0)
        .collect()
}

// =====================================================================
// 2. 普通 LRC 超长行慢滚（头尾 12% 停顿）
// =====================================================================

/// 一行的时间（纯 LRC 慢滚用）。`end_ms <= start_ms` 表示没有显式结束时间。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LrcLineTiming {
    pub start_ms: f64,
    pub end_ms: f64,
}

impl LrcLineTiming {
    pub fn new(start_ms: f64, end_ms: f64) -> Self {
        Self { start_ms, end_ms }
    }
}

/// 普通 LRC 行的有效时长（ms）：显式 `end > start` 用差值，否则用下一行 `start` 差值，
/// 都没有则 5000ms；最后夹到 `1200..=20_000`（AF `plain_lrc_duration_ms`）。
pub fn plain_lrc_duration_ms(lines: &[LrcLineTiming], index: usize) -> f64 {
    let Some(line) = lines.get(index) else {
        return 5000.0;
    };
    let raw = if line.end_ms > line.start_ms {
        line.end_ms - line.start_ms
    } else if let Some(next) = lines.get(index + 1) {
        if next.start_ms > line.start_ms {
            next.start_ms - line.start_ms
        } else {
            5000.0
        }
    } else {
        5000.0
    };
    if raw.is_finite() {
        raw.clamp(1200.0, 20_000.0)
    } else {
        5000.0
    }
}

/// 普通 LRC 行的有效结束时间（`start + duration`，AF `plain_lrc_effective_end_ms`）。
pub fn plain_lrc_effective_end_ms(lines: &[LrcLineTiming], index: usize) -> f64 {
    match lines.get(index) {
        Some(line) => line.start_ms + plain_lrc_duration_ms(lines, index),
        None => 0.0,
    }
}

/// 按当前行时长计算普通 LRC 超长行横向慢滚进度（AF `plain_lrc_scroll_progress`）。
///
/// 头尾各留 **12%** 停顿，中间用 smoothstep `t²(3−2t)` 缓动；返回值 `0..=1`。
/// 没有逐字信息时用它，有逐字时用 `playhead_x` / `word_playhead_x`。
pub fn plain_lrc_scroll_progress(lines: &[LrcLineTiming], index: usize, playback_ms: f64) -> f32 {
    let Some(line) = lines.get(index) else {
        return 0.0;
    };
    if !playback_ms.is_finite() || !line.start_ms.is_finite() {
        return 0.0;
    }
    let dur_ms = plain_lrc_duration_ms(lines, index);
    let p = ((playback_ms - line.start_ms) / dur_ms).clamp(0.0, 1.0) as f32;
    let t = ((p - 0.12) / (0.88 - 0.12)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

// =====================================================================
// 3. 弹簧与水平滚动
// =====================================================================

/// 动效策略（对应系统「减少动态效果」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MotionPolicy {
    #[default]
    Standard,
    Reduced,
}

/// 二阶阻尼弹簧参数（`F = -stiffness * (x - target) - damping * v`，AF `SpringSpec`）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpringSpec {
    pub stiffness: f32,
    pub damping: f32,
    pub mass: f32,
}

impl SpringSpec {
    pub const fn new(stiffness: f32, damping: f32, mass: f32) -> Self {
        Self {
            stiffness,
            damping,
            mass,
        }
    }

    /// AF `snappy`。
    pub const fn snappy() -> Self {
        Self::new(320.0, 36.0, 1.0)
    }

    /// AF `gentle`。
    pub const fn gentle() -> Self {
        Self::new(120.0, 22.0, 1.0)
    }

    /// AF `bouncy`。
    pub const fn bouncy() -> Self {
        Self::new(240.0, 14.0, 1.0)
    }

    /// 歌词滚行预设（150 / 24.5）。
    pub const fn lyric_scroll() -> Self {
        Self::new(150.0, 24.5, 1.0)
    }

    /// 歌词焦点缩放与辉光预设（220 / 25）。
    pub const fn lyric_focus() -> Self {
        Self::new(220.0, 25.0, 1.0)
    }

    /// 任务栏岛位/块位克制弹簧（960 / 62.5）。
    pub const fn taskbar_restrained() -> Self {
        Self::new(960.0, 62.5, 1.0)
    }

    fn is_valid(self) -> bool {
        self.stiffness.is_finite()
            && self.stiffness > 0.0
            && self.damping.is_finite()
            && self.damping >= 0.0
            && self.mass.is_finite()
            && self.mass > 0.0
    }
}

impl Default for SpringSpec {
    fn default() -> Self {
        Self::snappy()
    }
}

/// 清洗外部传入的弹簧参数（AF `sanitize_spring_spec`）：非法刚度 / 阻尼退回 `default`。
pub fn sanitize_spring_spec(stiffness: f32, damping: f32, default: SpringSpec) -> SpringSpec {
    let k = if stiffness.is_finite() && stiffness > 0.0 {
        stiffness
    } else {
        default.stiffness
    };
    let c = if damping.is_finite() && damping >= 0.0 {
        damping
    } else {
        default.damping
    };
    SpringSpec::new(k, c, 1.0)
}

/// 一维连续速度弹簧通道（AF `Spring` 的移植：无条件稳定隐式中点法 + 子步长积分）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spring {
    pub value: f32,
    pub velocity: f32,
    pub target: f32,
    pub spec: SpringSpec,
    pub policy: MotionPolicy,
}

impl Spring {
    /// 按标准策略创建从 `from` 指向 `target` 的弹簧。
    pub fn new(spec: SpringSpec, from: f32, target: f32) -> Self {
        Self::with_policy(spec, from, target, MotionPolicy::Standard)
    }

    /// 创建初始静止在 `value` 的弹簧。
    pub fn at(spec: SpringSpec, value: f32) -> Self {
        Self::new(spec, value, value)
    }

    /// 按指定策略创建；`Reduced` 下创建即直接落到 `target`。
    pub fn with_policy(spec: SpringSpec, from: f32, target: f32, policy: MotionPolicy) -> Self {
        let (clean_from, clean_target) = match (from.is_finite(), target.is_finite()) {
            (true, true) => (from, target),
            (false, true) => (target, target),
            (true, false) => (from, from),
            (false, false) => (0.0, 0.0),
        };
        let initial = match policy {
            MotionPolicy::Standard => clean_from,
            MotionPolicy::Reduced => clean_target,
        };
        Self {
            value: initial,
            velocity: 0.0,
            target: clean_target,
            spec,
            policy,
        }
    }

    /// 更新目标并保持位置/速度连续；`Reduced` 下直接落到新目标。
    pub fn set_target(&mut self, target: f32) {
        if !target.is_finite() {
            return;
        }
        match self.policy {
            MotionPolicy::Standard => self.target = target,
            MotionPolicy::Reduced => self.snap_to(target),
        }
    }

    /// 立即跳到指定值并清零速度。
    pub fn snap_to(&mut self, value: f32) {
        if !value.is_finite() {
            return;
        }
        self.value = value;
        self.target = value;
        self.velocity = 0.0;
    }

    /// 位置误差与速度均小于收敛容差（无有效有限目标时视为静止）。
    pub fn is_settled(&self) -> bool {
        if !self.target.is_finite() {
            return true;
        }
        if !self.value.is_finite() || !self.velocity.is_finite() {
            return false;
        }
        let pos_settled = (self.value - self.target).abs() < DEFAULT_EPSILON;
        pos_settled && self.velocity.abs() < DEFAULT_EPSILON
    }

    /// 推进单步 `dt` 秒（AF `Spring::step` 的隐式中点法积分）。
    pub fn step(&mut self, dt: f32) {
        if dt <= 0.0 || !dt.is_finite() {
            return;
        }
        if !self.target.is_finite() {
            let fallback = if self.value.is_finite() { self.value } else { 0.0 };
            self.snap_to(fallback);
            return;
        }
        if !self.value.is_finite() || !self.velocity.is_finite() {
            self.snap_to(self.target);
            return;
        }
        if self.policy == MotionPolicy::Reduced || !self.spec.is_valid() || self.is_settled() {
            self.snap_to(self.target);
            return;
        }

        let prev_value = self.value;
        let clamped_dt = f64::from(dt.min(MAX_STEP_DT_S));
        let steps = ((clamped_dt / f64::from(MAX_SUBSTEP_DT_S)).ceil() as u32).max(1);
        let h = clamped_dt / f64::from(steps);
        let alpha = f64::from(self.spec.stiffness) / f64::from(self.spec.mass);
        let beta = f64::from(self.spec.damping) / f64::from(self.spec.mass);
        let half_h = 0.5 * h;
        let decay = half_h * beta + 0.25 * h * h * alpha;
        let denom = 1.0 + decay;
        let numer_v = 1.0 - decay;
        let eps = f64::from(DEFAULT_EPSILON);

        // f64 位移空间积分，避免大坐标下 f32 ULP 截断让稳态速度永不归零。
        let mut d = f64::from(self.value) - f64::from(self.target);
        let mut v = f64::from(self.velocity);
        for _ in 0..steps {
            let next_v = (numer_v * v - h * alpha * d) / denom;
            d += half_h * (v + next_v);
            v = next_v;
            if d.abs() < eps && v.abs() < eps {
                self.snap_to(self.target);
                return;
            }
        }
        let next_value = (f64::from(self.target) + d) as f32;
        let next_velocity = v as f32;
        if (next_value - self.target).abs() < DEFAULT_EPSILON
            && (next_velocity.abs() < DEFAULT_EPSILON || (next_value == prev_value && next_velocity.abs() < 0.1))
        {
            self.snap_to(self.target);
        } else {
            self.value = next_value;
            self.velocity = next_velocity;
        }
    }
}

/// 逐字水平滚动目标：唱头 x 减去 `inner_w × anchor_ratio`（锚点夹到 `0.5..=0.8`，
/// 非有限按 0.65），结果夹到 `0..=overflow_px`（AF 水平弹簧区段）。
pub fn playhead_scroll_target(playhead_x_px: f32, inner_w: f32, anchor_ratio: f32, overflow_px: f32) -> f32 {
    let overflow = clean_non_negative(overflow_px);
    let inner_w = clean_non_negative(inner_w);
    let ratio = if anchor_ratio.is_finite() {
        anchor_ratio.clamp(0.5, 0.8)
    } else {
        DEFAULT_HORIZONTAL_ANCHOR_RATIO
    };
    let playhead = if playhead_x_px.is_finite() { playhead_x_px } else { 0.0 };
    (playhead - inner_w * ratio).clamp(0.0, overflow)
}

/// 普通 LRC 超长行水平滚动目标：`overflow_px × progress`（progress 夹到 0..=1）。
pub fn plain_scroll_target(overflow_px: f32, progress: f32) -> f32 {
    let overflow = clean_non_negative(overflow_px);
    let p = if progress.is_finite() {
        progress.clamp(0.0, 1.0)
    } else {
        0.0
    };
    (overflow * p).clamp(0.0, overflow)
}

fn clean_non_negative(v: f32) -> f32 {
    if v.is_finite() && v > 0.0 { v } else { 0.0 }
}

/// 水平滚动弹簧状态（AF `horizontal_scroll` 的移植）。
///
/// 关键行为是**换行归零**：换行 / 锚点失效 / 行不再超长时调用方传 `snap = true`
/// （或调用 [`Self::reset`]），弹簧立即回到 0 并清零速度；否则平滑追 `target`。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HorizontalScroll {
    pub spring: Spring,
    pub overflow_px: f32,
}

impl HorizontalScroll {
    pub fn new(spec: SpringSpec) -> Self {
        Self {
            spring: Spring::at(spec, 0.0),
            overflow_px: 0.0,
        }
    }

    /// 推进一帧：`target` 内部夹到 `0..=overflow_px`；`snap = true` 时直接落位
    /// （换行/首次初始化/减少动效），否则 `set_target` + `step(dt_s)`。返回夹好的当前值。
    pub fn update(&mut self, target: f32, overflow_px: f32, dt_s: f32, snap: bool) -> f32 {
        let overflow = clean_non_negative(overflow_px);
        self.overflow_px = overflow;
        let target = if target.is_finite() {
            target.clamp(0.0, overflow)
        } else {
            0.0
        };
        if snap || self.spring.policy == MotionPolicy::Reduced {
            self.spring.snap_to(target);
        } else {
            self.spring.set_target(target);
            self.spring.step(dt_s);
        }
        self.spring.value.clamp(0.0, overflow)
    }

    /// 换行归零：跳到 0、清速度、清 overflow。
    pub fn reset(&mut self) -> f32 {
        self.overflow_px = 0.0;
        self.spring.snap_to(0.0);
        0.0
    }

    pub fn value(&self) -> f32 {
        self.spring.value.clamp(0.0, self.overflow_px)
    }

    pub fn is_settled(&self) -> bool {
        self.spring.is_settled()
    }
}

// =====================================================================
// 4. 4 轴逐字微动效
// =====================================================================

/// 轴 1：高亮推进粒度。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LyricHighlightGranularity {
    #[default]
    Char,
    Word,
    Line,
}

/// 轴 2：扫字填充方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LyricFillStyle {
    #[default]
    SharpSweep,
    SoftFeather,
    WordFade,
}

/// 轴 3：动态形变。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LyricMotionStyle {
    #[default]
    None,
    SpringLift,
    GentleScale,
}

/// 逐字歌词特效预设（AF `LyricWordEffectKind`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LyricWordEffectKind {
    #[default]
    Sweep,
    Feather,
    SpringLift,
    LuminousGlow,
    FocusDepth,
}

/// 4 轴正交歌词特效配置（AF `LyricEffectConfig`；长度单位为物理像素）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LyricEffectConfig {
    pub granularity: LyricHighlightGranularity,
    pub fill: LyricFillStyle,
    pub motion: LyricMotionStyle,
    pub spring_lift: f32,
    pub word_glow: bool,
    pub glow_radius: f32,
    pub glow_strength: f32,
    pub unsung_defocus: bool,
    pub inactive_blur: f32,
}

impl Default for LyricEffectConfig {
    /// 默认 = `Sweep` 预设：只做整字形硬扫，没有任何微抬/缩放/辉光/失焦。
    fn default() -> Self {
        Self::from_preset(LyricWordEffectKind::Sweep)
    }
}

impl LyricEffectConfig {
    /// 由预设派生（AF `LyricEffectConfig::from_preset`）。
    pub const fn from_preset(preset: LyricWordEffectKind) -> Self {
        let (granularity, fill, motion, word_glow, unsung_defocus) = match preset {
            LyricWordEffectKind::Sweep => (
                LyricHighlightGranularity::Char,
                LyricFillStyle::SharpSweep,
                LyricMotionStyle::None,
                false,
                false,
            ),
            LyricWordEffectKind::Feather => (
                LyricHighlightGranularity::Char,
                LyricFillStyle::SoftFeather,
                LyricMotionStyle::None,
                false,
                false,
            ),
            LyricWordEffectKind::SpringLift => (
                LyricHighlightGranularity::Char,
                LyricFillStyle::SharpSweep,
                LyricMotionStyle::SpringLift,
                false,
                false,
            ),
            LyricWordEffectKind::LuminousGlow => (
                LyricHighlightGranularity::Char,
                LyricFillStyle::SharpSweep,
                LyricMotionStyle::None,
                true,
                false,
            ),
            LyricWordEffectKind::FocusDepth => (
                LyricHighlightGranularity::Word,
                LyricFillStyle::WordFade,
                LyricMotionStyle::GentleScale,
                false,
                true,
            ),
        };
        Self {
            granularity,
            fill,
            motion,
            spring_lift: 5.0,
            word_glow,
            glow_radius: 23.0,
            glow_strength: 0.75,
            unsung_defocus,
            inactive_blur: 1.9,
        }
    }
}

/// [`eval_glyph_effect`] 的全部输入。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlyphEffectParams {
    pub effect: LyricEffectConfig,
    /// 任务栏（矮槽）档位 vs 桌面档位：影响微抬幅度、缩放幅度、失焦半径与辉光系数。
    pub is_taskbar: bool,
    pub is_dark: bool,
    pub high_contrast: bool,
    pub reduced_motion: bool,
    /// 行级缩放弹簧的当前值（会乘进字级缩放并夹到 ±[`MAX_GLYPH_SCALE`]）。
    pub line_scale: f32,
    /// 行级不透明度（0..=1）。
    pub line_opacity: f32,
    /// 未唱基础层相对高亮层的 alpha 系数（AF `base_alpha_factor`，如 0.32）。
    pub base_alpha_factor: f32,
    pub highlight: Rgba8,
    pub base: Rgba8,
    pub glow: Rgba8,
    pub core: Rgba8,
}

impl GlyphEffectParams {
    /// 由 `TextItem` 的两种颜色构造任务栏默认参数。
    ///
    /// 说明：Meowody 的行级不透明度/未唱 alpha 已经写在 `color` / `lit_color` 自身的
    /// alpha 里，因此这里 `line_opacity = base_alpha_factor = 1.0`，颜色 alpha 由
    /// `eval_glyph_effect` 原样保留（只叠加失焦系数）；需要 AF 式整体乘数时直接改字段。
    pub fn for_item(effect: LyricEffectConfig, highlight: Rgba8, base: Rgba8) -> Self {
        Self {
            effect,
            is_taskbar: true,
            is_dark: true,
            high_contrast: false,
            reduced_motion: false,
            line_scale: 1.0,
            line_opacity: 1.0,
            base_alpha_factor: 1.0,
            highlight,
            base,
            glow: highlight,
            core: highlight,
        }
    }
}

impl Default for GlyphEffectParams {
    fn default() -> Self {
        Self::for_item(LyricEffectConfig::default(), Rgba8::WHITE, Rgba8::WHITE)
    }
}

/// 一层辉光样本（颜色已含最终 alpha，`sigma_px` 是模糊半径）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlowSample {
    pub color: Rgba8,
    pub sigma_px: f32,
}

/// 单个字形在给定播放进度下的完整调制结果（AF `emit_word_effect_glyph` 的纯计算部分）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlyphEffect {
    /// 轴 1 选出的高亮进度 `p`（0..=1）。
    pub progress: f32,
    /// 轴 2 扫字比例（`p >= 0.999` 时为 1.0）。
    pub sweep_start: f32,
    /// 轴 2 羽化宽度（字形宽度的比例；`SoftFeather` = 0.45，其余 0）。
    pub sweep_feather: f32,
    /// 轴 3：字级微抬位移（物理像素，负 = 向上）。
    pub lift_px: f32,
    /// 轴 3：字级缩放系数（含 `line_scale`，夹到 ≤ 1.25）。
    pub scale: f32,
    /// 轴 4：未唱/已唱失焦模糊半径（物理像素；0 = 不模糊）。
    pub blur_px: f32,
    /// 轴 4：失焦透明度系数（0..=1；1 = 不调）。
    pub defocus_opacity: f32,
    /// 基础层（未唱）最终颜色（alpha 已乘好）。
    pub base_color: Rgba8,
    /// 高亮层最终颜色（alpha 已乘好；`WordFade` 为 base↔highlight 的混色）。
    pub highlight_color: Rgba8,
    /// 是否画基础层（`p < 0.999` 且不是 `WordFade`）。
    pub draw_base: bool,
    /// 是否画高亮层（`p > 0.001`，或 `WordFade` 的混色层）。
    pub draw_highlight: bool,
    /// 外辉光（`word_glow` 打开且允许时 `Some`）。
    pub glow_outer: Option<GlowSample>,
    /// 内辉光（同上）。
    pub glow_inner: Option<GlowSample>,
}

fn clean_unit(v: f32, default: f32) -> f32 {
    if v.is_finite() { v.clamp(0.0, 1.0) } else { default }
}

/// 按比例乘 alpha（AF `scale_alpha`；系数非有限按 0，结果四舍五入）。
fn scale_color_alpha(color: Rgba8, factor: f32) -> Rgba8 {
    let f = if factor.is_finite() {
        factor.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let alpha = (f32::from(color.a) * f).round().clamp(0.0, 255.0) as u8;
    color.with_alpha(alpha)
}

/// 缓动 `smoothstep(edge0, edge1, x)`（AF 同名函数）。
pub fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    if (edge1 - edge0).abs() <= 1e-6 {
        return if x >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// 计算单个字形在给定 `(glyph_p, word_p)` 下的 4 轴微动效结果
/// （AF `emit_word_effect_glyph` 的纯函数版）。
///
/// 返回的 `lift_px / scale / blur_px / glow_*` 是给上层（或未来支持逐字形变换的
/// shader）用的参数——meowody 的 glyphon 文字层不能逐字缩放/位移/模糊，`text.rs`
/// 只消费其中的颜色、alpha 与字内扫字范围（`progress / sweep_* / draw_*`）。
///
/// 公式与原版一一对应（`is_taskbar = true` 为任务栏档）：
/// - 粒度：`Char → glyph_p`、`Word → word_p`、`Line → 1.0`。
/// - `SpringLift`：`arch = sin(pπ)`，`dy = -(arch + hold) × lift`，`scale = 1 + arch × 0.045`；
///   `p >= 0.999` 时 `hold = 0.18`（任务栏）/ 0.22（桌面），`lift = clamp(0.36·spring_lift, 0.8, 2.0)`
///   （任务栏）或 `clamp(spring_lift, 1.0, 9.0)`（桌面）。
/// - `GentleScale`：`p<=0.001 → 0.94`、中间 `1.06`（任务栏）/ `1.11`（桌面）、`p>=0.999 → 1.0`。
/// - 未唱失焦（开关打开且非减少动效）：`p<=0.001 → (1.4, 0.52)` 任务栏 / `(2.1, 0.52)` 桌面；
///   中间 `(0, 1)`；`p>=0.999 → (0.2, 0.90)` 任务栏 / `(0.35, 0.90)` 桌面。
/// - 辉光：只在 `word_glow && !high_contrast && !reduced_motion && 未失焦` 且
///   `glow_strength > 0.01 && glow_radius > 0.5` 时产生；权重 `p` 中间
///   `0.85 + 0.35·sin(pπ)`、唱完 `0.72`、未开始 0；外半径 `clamp(r×(0.48+0.22·sin(pπ)), 3, 16)`，
///   内半径 `clamp(r×0.16, 1.2, 4.5)`；alpha = `glow_weight × strength × 系数`（暗色外 0.95 / 内 1.0）。
pub fn eval_glyph_effect(glyph_p: f32, word_p: f32, params: &GlyphEffectParams) -> GlyphEffect {
    let effect = params.effect;
    let reduced = params.reduced_motion;
    let is_taskbar = params.is_taskbar;

    let glow_radius = if effect.glow_radius.is_finite() {
        effect.glow_radius.max(0.0)
    } else {
        23.0
    };
    let glow_strength = if effect.glow_strength.is_finite() {
        effect.glow_strength.clamp(0.0, 2.0)
    } else {
        0.75
    };
    let spring_lift = if effect.spring_lift.is_finite() {
        effect.spring_lift
    } else {
        5.0
    };

    // 轴 1：高亮推进粒度。
    let p = match effect.granularity {
        LyricHighlightGranularity::Char => clean_unit(glyph_p, 0.0),
        LyricHighlightGranularity::Word => clean_unit(word_p, 0.0),
        LyricHighlightGranularity::Line => 1.0,
    };

    // 轴 3：动态形变。
    let (lift_px, word_scale) = if reduced {
        (0.0, 1.0)
    } else {
        match effect.motion {
            LyricMotionStyle::None => (0.0, 1.0),
            LyricMotionStyle::SpringLift => {
                let arch = (p * PI).sin();
                let hold = if p >= 0.999 {
                    if is_taskbar { 0.18 } else { 0.22 }
                } else {
                    0.0
                };
                let lift = if is_taskbar {
                    (spring_lift * 0.36).clamp(0.8, 2.0)
                } else {
                    spring_lift.clamp(1.0, 9.0)
                };
                let dy = -(arch * lift + hold * lift);
                let scale = if is_taskbar {
                    1.0 + arch * 0.045
                } else {
                    1.0 + arch * 0.09
                };
                (dy, scale)
            }
            LyricMotionStyle::GentleScale => {
                let scale = if p <= 0.001 {
                    0.94
                } else if p < 0.999 {
                    if is_taskbar { 1.06 } else { 1.11 }
                } else {
                    1.0
                };
                (0.0, scale)
            }
        }
    };

    // 轴 4：未唱失焦。
    let (defocus_blur, defocus_opacity) = if effect.unsung_defocus && !reduced {
        if p <= 0.001 {
            (if is_taskbar { 1.4 } else { 2.1 }, 0.52)
        } else if p < 0.999 {
            (0.0, 1.0)
        } else {
            (if is_taskbar { 0.2 } else { 0.35 }, 0.90)
        }
    } else {
        (0.0, 1.0)
    };

    let line_scale = if params.line_scale.is_finite() {
        params.line_scale.clamp(0.5, MAX_GLYPH_SCALE)
    } else {
        1.0
    };
    let scale = (line_scale * word_scale).min(MAX_GLYPH_SCALE);
    let line_opacity = clean_unit(params.line_opacity, 0.0);
    let base_alpha_factor = clean_unit(params.base_alpha_factor, 0.0);

    let (highlight_color, base_color) = if effect.fill == LyricFillStyle::WordFade {
        let mixed = params.base.mix(params.highlight, p);
        let fade_alpha = if effect.unsung_defocus && !reduced {
            defocus_opacity
        } else if p <= 0.001 {
            base_alpha_factor
        } else {
            1.0
        };
        let color = scale_color_alpha(mixed, line_opacity * fade_alpha);
        (color, color.with_alpha(0))
    } else {
        let base_color = scale_color_alpha(params.base, line_opacity * base_alpha_factor * defocus_opacity);
        let highlight_color = scale_color_alpha(params.highlight, line_opacity * defocus_opacity);
        (highlight_color, base_color)
    };

    let draw_base = effect.fill != LyricFillStyle::WordFade && p < 0.999;
    let draw_highlight = effect.fill == LyricFillStyle::WordFade || p > 0.001;
    let sweep_start = if effect.fill == LyricFillStyle::WordFade || p >= 0.999 {
        1.0
    } else {
        p
    };
    let sweep_feather = if effect.fill == LyricFillStyle::SoftFeather {
        0.45
    } else {
        0.0
    };

    // 辉光（外 + 内）。
    let can_glow = !reduced
        && !params.high_contrast
        && effect.word_glow
        && glow_strength > 0.01
        && glow_radius > 0.5
        && defocus_blur <= 0.01;
    let sin = (p * PI).sin();
    let glow_weight = if p > 0.001 && p < 0.999 {
        0.85 + 0.35 * sin
    } else if p >= 0.999 {
        0.72
    } else {
        0.0
    };
    let (glow_outer, glow_inner) = if can_glow && glow_weight > 0.02 {
        let outer_sigma = (glow_radius * (0.48 + 0.22 * sin)).clamp(3.0, 16.0);
        let outer_factor = if params.is_dark { 0.95 } else { 0.72 };
        let outer_color = scale_color_alpha(
            params.glow,
            line_opacity * defocus_opacity * glow_weight * glow_strength * outer_factor,
        );
        let inner_sigma = (glow_radius * 0.16).clamp(1.2, 4.5);
        let inner_factor = if params.is_dark { 1.0 } else { 0.88 };
        let inner_color = scale_color_alpha(
            params.core,
            line_opacity * defocus_opacity * glow_weight * glow_strength * inner_factor,
        );
        (
            if outer_color.a > 2 {
                Some(GlowSample {
                    color: outer_color,
                    sigma_px: outer_sigma,
                })
            } else {
                None
            },
            if inner_color.a > 2 {
                Some(GlowSample {
                    color: inner_color,
                    sigma_px: inner_sigma,
                })
            } else {
                None
            },
        )
    } else {
        (None, None)
    };

    GlyphEffect {
        progress: p,
        sweep_start,
        sweep_feather,
        lift_px,
        scale,
        blur_px: defocus_blur,
        defocus_opacity,
        base_color,
        highlight_color,
        draw_base,
        draw_highlight,
        glow_outer,
        glow_inner,
    }
}

// =====================================================================
// 5. 聚焦景深与边缘淡出
// =====================================================================

/// 相对当前行距离 `dist` 的聚焦景深目标 (scale, opacity, glow, blur)
/// （AF `LineAnim` 每帧目标；`base_blur` 是失焦半径上限 `inactive_blur`）。
///
/// - `dist = 0`：1.10 / 1.0 / glow 1.0 / blur 0；
/// - `dist = 1`：0.94 / 0.62 / 0 / `base_blur × 0.72`；
/// - `dist = 2`：0.86 / 0.44 / 0 / `base_blur × 1.15`；
/// - 其它：0.86 / 0.34 / 0 / `base_blur × 1.5`。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FocusDepthTarget {
    pub scale: f32,
    pub opacity: f32,
    pub glow: f32,
    pub blur_px: f32,
}

/// 计算某一行相对当前行的景深目标（AF 1138–1155 行）。
pub fn focus_depth_target(dist: usize, base_blur: f32) -> FocusDepthTarget {
    let (scale, opacity, glow): (f32, f32, f32) = match dist {
        0 => (1.10, 1.0, 1.0),
        1 => (0.94, 0.62, 0.0),
        2 => (0.86, 0.44, 0.0),
        _ => (0.86, 0.34, 0.0),
    };
    let base_blur = if base_blur.is_finite() {
        base_blur.clamp(0.0, 4.0)
    } else {
        0.0
    };
    let blur_px = if base_blur <= 0.01 || dist == 0 {
        0.0
    } else {
        match dist {
            1 => base_blur * 0.72,
            2 => base_blur * 1.15,
            _ => base_blur * 1.5,
        }
    };
    FocusDepthTarget {
        scale,
        opacity,
        glow,
        blur_px,
    }
}

/// 滚动视口上下边缘的淡出系数（AF 1971/2013 行）：
/// 带高 `fade_h = clamp(bounds_h × 0.22, 24, 56)`，`line_y` 距上下边不足 `fade_h`
/// 时用 smoothstep 淡出，返回 `0..=1`（与 `line.opacity` 相乘得最终不透明度）。
pub fn edge_fade_alpha(bounds_h: f32, line_y: f32) -> f32 {
    if !bounds_h.is_finite() || bounds_h <= 0.0 || !line_y.is_finite() {
        return 1.0;
    }
    let fade_h = (bounds_h * 0.22).clamp(24.0, 56.0);
    smoothstep(0.0, fade_h, line_y) * smoothstep(0.0, fade_h, bounds_h - line_y)
}

// =====================================================================
// 6. 按需唤醒
// =====================================================================

/// 第一个词段的开始时间（AF `first_word_start_ms`；忽略非有限值）。
pub fn first_word_start_ms(spans: &[LyricWordSpan]) -> Option<f64> {
    spans
        .iter()
        .map(|span| span.start_ms)
        .filter(|v| v.is_finite())
        .reduce(f64::min)
}

/// 当前是否有逐字扫字在推进（AF `has_active_word_sweep` 的判定：
/// 减少动效 / 未开逐字 / 时间非有限 / 空段 / 不在 [min_start, max_end) 内 ⇒ false）。
pub fn has_active_word_sweep(
    spans: &[LyricWordSpan],
    playback_ms: f64,
    reduced_motion: bool,
    word_by_word: bool,
) -> bool {
    if reduced_motion || !word_by_word || !playback_ms.is_finite() || spans.is_empty() {
        return false;
    }
    let min_start = spans.iter().map(|span| span.start_ms).fold(f64::INFINITY, f64::min);
    let max_end = spans.iter().map(|span| span.end_ms).fold(f64::NEG_INFINITY, f64::max);
    playback_ms >= min_start && playback_ms < max_end
}

/// 计算下一次需要唤醒的延迟（ms；AF `compute_next_wake_delay_ms`）。
///
/// 在候选目标（`word_first_start_ms`、`pan_start_ms`、下一行开始时间）中取
/// **严格大于**当前播放位置的最小差值，向上取整，夹到 `16..=60_000`。
/// 没有未来目标（或行尾已到）⇒ `None`（调用方可以休眠到外部事件）；
/// 非有限播放位置 ⇒ `None`。
pub fn compute_next_wake_delay_ms(
    lines: &[LrcLineTiming],
    active_idx: usize,
    playback_ms: f64,
    word_first_start_ms: Option<f64>,
    pan_start_ms: Option<f64>,
) -> Option<u32> {
    if !playback_ms.is_finite() {
        return None;
    }
    let mut min_delta_ms: Option<f64> = None;
    let mut consider = |target_ms: f64| {
        if target_ms.is_finite() && target_ms > playback_ms {
            let delta = target_ms - playback_ms;
            min_delta_ms = Some(match min_delta_ms {
                Some(prev) => prev.min(delta),
                None => delta,
            });
        }
    };
    if let Some(word_start_ms) = word_first_start_ms {
        consider(word_start_ms);
    }
    if let Some(pan_start_ms) = pan_start_ms {
        consider(pan_start_ms);
    }
    if let Some(next_line) = lines.get(active_idx + 1) {
        consider(next_line.start_ms);
    }
    min_delta_ms.map(|delta| {
        let rounded = delta.ceil();
        if !rounded.is_finite() {
            MAX_WAKE_DELAY_MS
        } else {
            rounded.clamp(f64::from(MIN_WAKE_DELAY_MS), f64::from(MAX_WAKE_DELAY_MS)) as u32
        }
    })
}

// =====================================================================
// 7. 自动对比度（≥ 4.5）
// =====================================================================

/// WCAG 2.1 sRGB 单通道线性化（与 AF `hct::srgb_to_linear` 一致的 0..1 口径）。
fn srgb_channel_to_linear(c: u8) -> f64 {
    let s = f64::from(c) / 255.0;
    if s <= 0.039_28 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG 2.1 相对亮度（忽略 alpha）。
pub fn relative_luminance(color: Rgba8) -> f64 {
    let r = srgb_channel_to_linear(color.r);
    let g = srgb_channel_to_linear(color.g);
    let b = srgb_channel_to_linear(color.b);
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// WCAG 2.1 对比度（1.0..=21.0，对称，忽略 alpha）。
pub fn contrast_ratio(a: Rgba8, b: Rgba8) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (lighter, darker) = if la >= lb { (la, lb) } else { (lb, la) };
    (lighter + 0.05) / (darker + 0.05)
}

/// 直通 sRGB 空间的 RGB 混合（AF `blend_rgb`；输出**不透明**）。
pub fn blend_rgb(a: Rgba8, b: Rgba8, t: f32) -> Rgba8 {
    let k = if t.is_finite() { t.clamp(0.0, 1.0) } else { 0.0 };
    let mix = |x: u8, y: u8| -> u8 { (f32::from(x) * (1.0 - k) + f32::from(y) * k).round().clamp(0.0, 255.0) as u8 };
    Rgba8::rgb(mix(a.r, b.r), mix(a.g, b.g), mix(a.b, b.b))
}

/// 自动对比度阈值（WCAG AA 正文 4.5:1）。
pub const MIN_LYRIC_CONTRAST: f64 = 4.5;

/// 歌词调色板输入（来自皮肤 / 主题）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LyricColorInput {
    /// 槽位背景色（对比度基准）。
    pub surface: Rgba8,
    /// 前景色（高对比模式与自动对比度的提亮终点）。
    pub foreground: Rgba8,
    /// 强调色（高亮起点）。
    pub accent: Rgba8,
    /// 次要文字色（未唱 / 底线色）。
    pub muted: Rgba8,
    /// 深色主题（决定辉光色是否向 fg 混 25%）。
    pub dark: bool,
}

/// 解析后的歌词三色（AF `resolve_lyric_colors` 返回值）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LyricColors {
    pub highlight: Rgba8,
    pub base: Rgba8,
    pub glow: Rgba8,
}

/// 解析 `(highlight, base, glow)` 歌词颜色（AF `resolve_lyric_colors`）。
///
/// - **高对比模式**：三色一律 `foreground`；
/// - **自动对比度（`auto_color`）**：高亮从 `blend(accent, foreground, 0.15)` 起，
///   若它相对 `surface` 的对比度 < **4.5**，按 `t = 0.3 ..= 1.0`（步长 0.1）向
///   `foreground` 混，取第一个达到 ≥ 4.5 的；底线 = `muted`；辉光在深色主题下为
///   `blend(highlight, foreground, 0.25)`，浅色主题就是 `highlight`；
/// - **关闭自动对比度**：高亮 = `custom_hi.unwrap_or(accent)`，底线 =
///   `custom_base.unwrap_or(muted)`，辉光 = 高亮。
///
/// 调用方可在应用前用 [`contrast_ratio`] 自检 `highlight` 对 `surface` 的比值。
pub fn resolve_lyric_colors(
    input: &LyricColorInput,
    auto_color: bool,
    custom_hi: Option<Rgba8>,
    custom_base: Option<Rgba8>,
    high_contrast: bool,
) -> LyricColors {
    if high_contrast {
        let fg = input.foreground;
        return LyricColors {
            highlight: fg,
            base: fg,
            glow: fg,
        };
    }
    if auto_color {
        let surface = input.surface;
        let accent = input.accent;
        let fg = input.foreground;
        let mut hi = blend_rgb(accent, fg, 0.15);
        if contrast_ratio(hi, surface) < MIN_LYRIC_CONTRAST {
            for step in 3..=10 {
                let t = (step as f32) * 0.1;
                hi = blend_rgb(accent, fg, t);
                if contrast_ratio(hi, surface) >= MIN_LYRIC_CONTRAST {
                    break;
                }
            }
        }
        let base = input.muted;
        let glow = if input.dark { blend_rgb(hi, fg, 0.25) } else { hi };
        LyricColors {
            highlight: hi,
            base,
            glow,
        }
    } else {
        let hi = custom_hi.unwrap_or(input.accent);
        let base = custom_base.unwrap_or(input.muted);
        LyricColors {
            highlight: hi,
            base,
            glow: hi,
        }
    }
}

/// 把 `fg` 向 `surface` 对比度不足 `min_ratio` 时逐级提亮/压暗到刚好满足
/// （对自动对比度仍不达标的情形兜底；黑白终点总能达到 21:1）。
/// 返回的仍是 `fg`（与 `surface` 的对比度 ≥ min）或黑/白之一。
pub fn ensure_contrast(fg: Rgba8, surface: Rgba8, min_ratio: f64) -> Rgba8 {
    if contrast_ratio(fg, surface) >= min_ratio {
        return fg;
    }
    let black = Rgba8::BLACK;
    let white = Rgba8::WHITE;
    let target = if contrast_ratio(white, surface) >= contrast_ratio(black, surface) {
        white
    } else {
        black
    };
    for step in 1..=10 {
        let t = (step as f32) * 0.1;
        let candidate = blend_rgb(fg, target, t);
        if contrast_ratio(candidate, surface) >= min_ratio {
            return candidate;
        }
    }
    target
}

// =====================================================================
// 8. 矮槽双行三级压缩
// =====================================================================

/// 矮槽双行压缩档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactLevel {
    /// 档 1：原始行高 + 原始行距，完整双行。
    Full,
    /// 档 2：原始行高，行距收紧到刚好放下。
    TightGap,
    /// 档 3：行高按比例压向 `1.10em` 下限，行距归零。
    Compressed,
    /// 放不下双行：只保留主行（`fits_two_rows = false`）。
    SingleRow,
}

/// 矮槽双行排版度量（AF `TaskbarRowMetrics`）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompactRowMetrics {
    pub level: CompactLevel,
    pub content_top: f32,
    pub usable_h: f32,
    pub primary_lh: f32,
    pub secondary_lh: f32,
    pub effective_gap: f32,
    pub fits_two_rows: bool,
    pub secondary_ratio: f32,
    pub row1_y: f32,
    pub row2_y: f32,
    pub above_y: f32,
    pub below_y: f32,
}

/// 矮槽双行三级压缩（AF `compute_taskbar_row_metrics` 的纯函数版）。
///
/// 固定安全留白：顶 2px、底 1px。行高：
/// - 自然行高 `nat = max(shaped_h, ceil(size × 1.24))`；
/// - 最小行高 `min = size × 1.10`。
///
/// 档位判定顺序（与 AF 完全一致）：
/// 1. `nat1 + gap + nat2 <= usable` ⇒ **Full**（原始行高/行距）；
/// 2. `nat1 + nat2 <= usable` ⇒ **TightGap**（行距压到 `usable − nat1 − nat2`）；
/// 3. `min1 + min2 <= usable` ⇒ **Compressed**（两行按同一 `t` 从最小行高线性插值到
///    自然行高，`t = (usable − min_sum)/(nat_sum − min_sum)`；行距 0）；
/// 4. 否则 ⇒ **SingleRow**（主行 `min(nat1, usable)`，副行最小行高，`fits_two_rows=false`）。
pub fn compute_compact_row_metrics(
    bounds: Rect,
    primary_size: f32,
    secondary_size: f32,
    gap: f32,
    shaped_primary_h: f32,
    shaped_secondary_h: f32,
) -> CompactRowMetrics {
    let top_safe_pad = 2.0f32;
    let bottom_safe_pad = 1.0f32;
    let content_top = bounds.y as f32 + top_safe_pad;
    let usable_h = (bounds.h as f32 - top_safe_pad - bottom_safe_pad).max(1.0);

    let primary_size = if primary_size.is_finite() {
        primary_size.max(0.0)
    } else {
        0.0
    };
    let secondary_size = if secondary_size.is_finite() {
        secondary_size.max(0.0)
    } else {
        0.0
    };
    let gap = if gap.is_finite() { gap.max(0.0) } else { 0.0 };
    let shaped_primary_h = if shaped_primary_h.is_finite() {
        shaped_primary_h.max(0.0)
    } else {
        0.0
    };
    let shaped_secondary_h = if shaped_secondary_h.is_finite() {
        shaped_secondary_h.max(0.0)
    } else {
        0.0
    };

    let compact_primary_lh = (primary_size * 1.24).ceil();
    let compact_secondary_lh = (secondary_size * 1.24).ceil();
    let min_primary_lh = primary_size * 1.10;
    let min_secondary_lh = secondary_size * 1.10;
    let nat_primary_lh = shaped_primary_h.max(compact_primary_lh);
    let nat_secondary_lh = shaped_secondary_h.max(compact_secondary_lh);

    let (level, primary_lh, secondary_lh, effective_gap, fits_two_rows) =
        if nat_primary_lh + gap + nat_secondary_lh <= usable_h {
            (CompactLevel::Full, nat_primary_lh, nat_secondary_lh, gap, true)
        } else if nat_primary_lh + nat_secondary_lh <= usable_h {
            let g = (usable_h - nat_primary_lh - nat_secondary_lh).clamp(0.0, gap);
            (CompactLevel::TightGap, nat_primary_lh, nat_secondary_lh, g, true)
        } else if min_primary_lh + min_secondary_lh <= usable_h {
            let nat_sum = nat_primary_lh + nat_secondary_lh;
            let min_sum = min_primary_lh + min_secondary_lh;
            let t = if nat_sum > min_sum + 1e-4 {
                ((usable_h - min_sum) / (nat_sum - min_sum)).clamp(0.0, 1.0)
            } else {
                0.0
            };
            (
                CompactLevel::Compressed,
                min_primary_lh + (nat_primary_lh - min_primary_lh) * t,
                min_secondary_lh + (nat_secondary_lh - min_secondary_lh) * t,
                0.0,
                true,
            )
        } else {
            (
                CompactLevel::SingleRow,
                nat_primary_lh.min(usable_h),
                min_secondary_lh,
                0.0,
                false,
            )
        };

    let secondary_ratio = if primary_size > 0.0 {
        (secondary_size / primary_size).clamp(0.72, 1.0)
    } else {
        0.82
    };
    let two_row_total = primary_lh + effective_gap + secondary_lh;
    let block_top = content_top + (usable_h - two_row_total).max(0.0) * 0.5;
    let min_row1_y = bounds.y as f32 + primary_lh * 0.5;
    let max_row2_y = bounds.y as f32 + bounds.h as f32 - secondary_lh * 0.5;
    let row1_y = (block_top + primary_lh * 0.5)
        .round()
        .clamp(min_row1_y, max_row2_y.max(min_row1_y));
    let raw_row2_y = block_top + primary_lh + effective_gap + secondary_lh * 0.5;
    let row2_y = if fits_two_rows {
        let min_row2_y = row1_y + (primary_lh + secondary_lh) * 0.5;
        let lo = min_row2_y.ceil();
        let hi = max_row2_y.floor();
        if lo <= hi {
            raw_row2_y.round().clamp(lo, hi)
        } else {
            raw_row2_y.clamp(min_row2_y.min(max_row2_y), max_row2_y.max(min_row2_y))
        }
    } else {
        raw_row2_y.round()
    };
    let row_step = (row2_y - row1_y).max(primary_size);
    let above_y = row1_y - row_step;
    let below_y = row2_y + row_step;

    CompactRowMetrics {
        level,
        content_top,
        usable_h,
        primary_lh,
        secondary_lh,
        effective_gap,
        fits_two_rows,
        secondary_ratio,
        row1_y,
        row2_y,
        above_y,
        below_y,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f32, b: f32, eps: f32) {
        assert!((a - b).abs() <= eps, "expected {b} (±{eps}), got {a}");
    }

    fn glyphs_uniform(n: usize, step: f32) -> Vec<GlyphPos> {
        (0..n).map(|i| GlyphPos::new(i, i as f32 * step, step)).collect()
    }

    // ---- 1. 词段映射 ----

    #[test]
    fn build_word_spans_maps_repeated_words_sequentially() {
        let words = vec![
            LyricWordInput::new("hoho", 100.0, 200.0),
            LyricWordInput::new("hoho", 300.0, 400.0),
        ];
        let spans = build_word_spans("hoho hoho", &words);
        assert_eq!(spans.len(), 2);
        assert_eq!((spans[0].char_start, spans[0].char_end), (0, 4));
        assert_eq!((spans[1].char_start, spans[1].char_end), (5, 9));
        assert_eq!(spans[0].start_ms, 100.0);
        assert_eq!(spans[0].end_ms, 200.0);
        // 字符区间与文本里的实际位置一致
        let chars: Vec<char> = "hoho hoho".chars().collect();
        assert_eq!(chars[5..9].iter().collect::<String>(), "hoho");
    }

    #[test]
    fn build_word_spans_uses_char_indices_for_cjk() {
        let words = vec![
            LyricWordInput::new("你好", 0.0, 500.0),
            LyricWordInput::new("世界", 500.0, 1000.0),
        ];
        let spans = build_word_spans("你好世界", &words);
        assert_eq!(spans.len(), 2);
        assert_eq!((spans[0].char_start, spans[0].char_end), (0, 2));
        assert_eq!((spans[1].char_start, spans[1].char_end), (2, 4));
    }

    #[test]
    fn build_word_spans_skips_empty_words_and_enforces_min_duration() {
        let words = vec![
            LyricWordInput::new("", 0.0, 100.0),
            LyricWordInput::new("a", 100.0, 100.0),
            LyricWordInput::new("b", f64::NAN, 200.0),
        ];
        let spans = build_word_spans("ab", &words);
        assert_eq!(spans.len(), 1);
        assert_eq!((spans[0].char_start, spans[0].char_end), (0, 1));
        assert_eq!(spans[0].end_ms, 180.0, "end 至少比 start 大 80ms");
    }

    #[test]
    fn build_word_spans_empty_inputs_yield_empty() {
        assert!(build_word_spans("", &[LyricWordInput::new("a", 0.0, 1.0)]).is_empty());
        assert!(build_word_spans("abc", &[]).is_empty());
    }

    #[test]
    fn build_word_spans_ignores_newlines_in_logical_indices() {
        let words = vec![
            LyricWordInput::new("ab", 0.0, 100.0),
            LyricWordInput::new("cd", 100.0, 200.0),
        ];
        let spans = build_word_spans("a\nbcd", &words);
        // 逻辑字符 = "abcd"
        assert_eq!(spans.len(), 2);
        assert_eq!((spans[0].char_start, spans[0].char_end), (0, 2));
        assert_eq!((spans[1].char_start, spans[1].char_end), (2, 4));
    }

    // ---- 字形进度 ----

    #[test]
    fn glyph_progress_follows_word_timing_and_width() {
        let glyphs = glyphs_uniform(2, 100.0);
        let spans = vec![LyricWordSpan::new(0, 2, 1000.0, 2000.0)];

        assert_eq!(eval_glyph_progress(200.0, &glyphs, 0, &spans, 500.0), (0.0, 0.0));
        assert_eq!(eval_glyph_progress(200.0, &glyphs, 0, &spans, 1000.0), (0.0, 0.0));

        // 1250ms：word_p = 0.25，唱头 x = 50 → 第一个字亮 50%，第二个字 0%
        let (g0, w0) = eval_glyph_progress(200.0, &glyphs, 0, &spans, 1250.0);
        approx(g0, 0.5, 1e-4);
        approx(w0, 0.25, 1e-4);
        let (g1, w1) = eval_glyph_progress(200.0, &glyphs, 1, &spans, 1250.0);
        approx(g1, 0.0, 1e-4);
        approx(w1, 0.25, 1e-4);

        // 1500ms：word_p = 0.5，唱头 x = 100 → 第一个字 100%，第二个字 0%
        let (g0, _) = eval_glyph_progress(200.0, &glyphs, 0, &spans, 1500.0);
        let (g1, _) = eval_glyph_progress(200.0, &glyphs, 1, &spans, 1500.0);
        approx(g0, 1.0, 1e-4);
        approx(g1, 0.0, 1e-4);

        assert_eq!(eval_glyph_progress(200.0, &glyphs, 0, &spans, 2000.0), (1.0, 1.0));
        assert_eq!(eval_glyph_progress(200.0, &glyphs, 0, &spans, 2500.0), (1.0, 1.0));
    }

    #[test]
    fn glyph_progress_uses_word_local_progress_for_word_granularity() {
        // 两段："ab"(0..2) 与 "cd"(2..4)；第二段在 3000..4000
        let glyphs = glyphs_uniform(4, 50.0);
        let spans = vec![
            LyricWordSpan::new(0, 2, 1000.0, 2000.0),
            LyricWordSpan::new(2, 4, 3000.0, 4000.0),
        ];
        // 3250ms：第二段 word_p=.25；段区间 x 100..200，唱头 125；字 2 的 x 区间 100..150 → .5
        let (g2, w2) = eval_glyph_progress(200.0, &glyphs, 2, &spans, 3250.0);
        approx(w2, 0.25, 1e-4);
        approx(g2, 0.5, 1e-4);
        // 3500ms：word_p=.5，唱头 150 → 字 2 已满（与按字数加权口径一致）
        let (g2, w2) = eval_glyph_progress(200.0, &glyphs, 2, &spans, 3500.0);
        approx(w2, 0.5, 1e-4);
        approx(g2, 1.0, 1e-4);

        // 2500ms（词间空档）：第一段已完 → 段外字按 prev_finished
        let (g2, w2) = eval_glyph_progress(200.0, &glyphs, 2, &spans, 2500.0);
        // cluster 2 属于第二段但还没开始 → (0, 0)
        assert_eq!((g2, w2), (0.0, 0.0));

        // cluster 落在空档（不在任何段）：构造一个 cluster=99 的字形，前一段已结束 ⇒ (1,1)
        let gap_glyph = vec![GlyphPos::new(99, 300.0, 10.0)];
        let spans2 = vec![LyricWordSpan::new(0, 2, 1000.0, 2000.0)];
        assert_eq!(eval_glyph_progress(310.0, &gap_glyph, 0, &spans2, 1500.0), (0.0, 0.0));
        assert_eq!(eval_glyph_progress(310.0, &gap_glyph, 0, &spans2, 2500.0), (1.0, 1.0));
    }

    #[test]
    fn glyph_progress_non_finite_and_empty_fallbacks_are_all_lit() {
        let glyphs = glyphs_uniform(2, 100.0);
        let spans = vec![LyricWordSpan::new(0, 2, 1000.0, 2000.0)];
        assert_eq!(eval_glyph_progress(200.0, &glyphs, 0, &spans, f64::NAN), (1.0, 1.0));
        assert_eq!(eval_glyph_progress(200.0, &glyphs, 0, &[], 1500.0), (1.0, 1.0));
        assert_eq!(eval_glyph_progress(0.0, &glyphs, 0, &spans, 1500.0), (1.0, 1.0));
        assert_eq!(eval_glyph_progress(200.0, &glyphs, 9, &spans, 1500.0), (1.0, 1.0));
    }

    #[test]
    fn glyph_progress_handles_zero_width_span_geometry() {
        // 段内字形全部挤在同一点 ⇒ 段宽 0 → 退回 (word_p, word_p)
        let glyphs = vec![GlyphPos::new(0, 50.0, 10.0), GlyphPos::new(1, 50.0, 10.0)];
        let spans = vec![LyricWordSpan::new(0, 2, 1000.0, 2000.0)];
        let (g, w) = eval_glyph_progress(50.0, &glyphs, 0, &spans, 1250.0);
        approx(g, 0.25, 1e-4);
        approx(w, 0.25, 1e-4);
    }

    #[test]
    fn playhead_moves_through_spans_and_clamps() {
        let glyphs = glyphs_uniform(4, 50.0);
        let spans = vec![
            LyricWordSpan::new(0, 2, 1000.0, 2000.0),
            LyricWordSpan::new(2, 4, 3000.0, 4000.0),
        ];
        approx(playhead_x(200.0, &glyphs, &spans, 500.0), 0.0, 1e-4);
        approx(playhead_x(200.0, &glyphs, &spans, 1250.0), 25.0, 1e-4);
        approx(playhead_x(200.0, &glyphs, &spans, 2000.0), 100.0, 1e-4);
        approx(playhead_x(200.0, &glyphs, &spans, 2500.0), 100.0, 1e-4);
        approx(playhead_x(200.0, &glyphs, &spans, 3500.0), 150.0, 1e-4);
        approx(playhead_x(200.0, &glyphs, &spans, 4000.0), 200.0, 1e-4);
        approx(playhead_x(200.0, &glyphs, &spans, 9000.0), 200.0, 1e-4);
        // 退化输入
        assert_eq!(playhead_x(0.0, &glyphs, &spans, 1500.0), 0.0);
        assert_eq!(playhead_x(200.0, &[], &spans, 1500.0), 0.0);
        assert_eq!(playhead_x(200.0, &glyphs, &[], 1500.0), 0.0);
        assert_eq!(playhead_x(200.0, &glyphs, &spans, f64::INFINITY), 0.0);
    }

    #[test]
    fn span_x_range_clamps_to_width_and_needs_glyphs() {
        let glyphs = vec![GlyphPos::new(2, 10.0, 10.0), GlyphPos::new(3, 20.0, 10.0)];
        let span = LyricWordSpan::new(2, 4, 0.0, 100.0);
        assert_eq!(span_x_range(30.0, &glyphs, &span), Some((10.0, 30.0)));
        assert_eq!(span_x_range(15.0, &glyphs, &span), Some((10.0, 15.0)));
        assert_eq!(span_x_range(30.0, &glyphs, &LyricWordSpan::new(0, 2, 0.0, 100.0)), None);
        assert_eq!(span_x_range(0.0, &glyphs, &span), None);
    }

    #[test]
    fn word_playhead_tracks_soft_wipe_cursor_including_gaps() {
        // 四个字，每个 10px：区间 (0,10) (10,20) (20,30) (30,40)
        let ranges: Vec<(f32, f32)> = (0..4).map(|i| (i as f32 * 10.0, i as f32 * 10.0 + 10.0)).collect();
        let spans = vec![
            LyricWordSpan::new(0, 2, 1000.0, 2000.0),
            LyricWordSpan::new(2, 4, 3000.0, 4000.0),
        ];
        assert_eq!(word_playhead_x(&ranges, &spans, 500.0), Some(0.0));
        approx(word_playhead_x(&ranges, &spans, 1500.0).unwrap(), 10.0, 1e-4);
        // 第一段结束后的词间空档：停在第一段末端 x=20
        approx(word_playhead_x(&ranges, &spans, 2500.0).unwrap(), 20.0, 1e-4);
        approx(word_playhead_x(&ranges, &spans, 3500.0).unwrap(), 30.0, 1e-4);
        approx(word_playhead_x(&ranges, &spans, 5000.0).unwrap(), 40.0, 1e-4);
        // 非有限时间视为全亮
        approx(word_playhead_x(&ranges, &spans, f64::NAN).unwrap(), 40.0, 1e-4);
        // 无几何 / 无段 ⇒ None
        assert_eq!(word_playhead_x(&[], &spans, 1500.0), None);
        assert_eq!(word_playhead_x(&ranges, &[], 1500.0), None);
    }

    #[test]
    fn char_lit_progress_by_count_matches_word_weighted_progress() {
        let spans = vec![
            LyricWordSpan::new(0, 2, 1000.0, 2000.0),
            LyricWordSpan::new(2, 4, 3000.0, 4000.0),
        ];
        assert_eq!(char_lit_progress_by_count(0, &spans, 1500.0), Vec::<f32>::new());
        let p = char_lit_progress_by_count(4, &spans, 500.0);
        assert_eq!(p, vec![0.0, 0.0, 0.0, 0.0]);
        let p = char_lit_progress_by_count(4, &spans, 1500.0);
        // 1500ms：第一段 word_p=0.5 × 2 字 = 1.0 → 恰好唱完第 1 个字
        assert_eq!(p, vec![1.0, 0.0, 0.0, 0.0]);
        // 1750ms：第一段 1.5 字 → 第 1 字满、第 2 字半
        let p = char_lit_progress_by_count(4, &spans, 1750.0);
        assert_eq!(p, vec![1.0, 0.5, 0.0, 0.0]);
        let p = char_lit_progress_by_count(4, &spans, 2500.0);
        assert_eq!(p, vec![1.0, 1.0, 0.0, 0.0]);
        // 3500ms：第二段 word_p=0.5 × 2 字 = 1.0 → 第 3 字满、第 4 字未开始
        let p = char_lit_progress_by_count(4, &spans, 3500.0);
        assert_eq!(p, vec![1.0, 1.0, 1.0, 0.0]);
        let p = char_lit_progress_by_count(4, &spans, 3750.0);
        assert_eq!(p, vec![1.0, 1.0, 1.0, 0.5]);
        let p = char_lit_progress_by_count(4, &spans, 5000.0);
        assert_eq!(p, vec![1.0, 1.0, 1.0, 1.0]);
        // 空段 / 非有限时间 ⇒ 全 1
        assert_eq!(char_lit_progress_by_count(2, &[], 1000.0), vec![1.0, 1.0]);
        assert_eq!(char_lit_progress_by_count(2, &spans, f64::NAN), vec![1.0, 1.0]);
    }

    #[test]
    fn char_lit_progress_by_geometry_matches_eval_glyph_progress() {
        let ranges: Vec<(f32, f32)> = (0..4).map(|i| (i as f32 * 10.0, i as f32 * 10.0 + 10.0)).collect();
        let spans = vec![LyricWordSpan::new(0, 2, 1000.0, 2000.0)];
        let p = char_lit_progress(&ranges, &spans, 1500.0);
        // 段内 0..2 的 x 区间是 0..20，唱头 x=10 → 字 0 满、字 1 零；其余未开始
        assert_eq!(p, vec![1.0, 0.0, 0.0, 0.0]);
        let p = char_lit_progress(&ranges, &spans, 1250.0);
        approx(p[0], 0.5, 1e-4);
        approx(p[1], 0.0, 1e-4);
        assert_eq!(char_lit_progress(&[], &spans, 1500.0), Vec::<f32>::new());
        assert_eq!(char_lit_progress(&ranges, &spans, f64::NAN), vec![1.0, 1.0, 1.0, 1.0]);
    }

    // ---- 2. 普通 LRC 慢滚 ----

    #[test]
    fn plain_lrc_scroll_pauses_at_head_and_tail_and_eases_middle() {
        let lines = vec![LrcLineTiming::new(1000.0, 6000.0), LrcLineTiming::new(7000.0, 8000.0)];
        // 显式时长 5000ms；头 12% = 600ms ⇒ 1600ms 之前不动
        assert_eq!(plain_lrc_scroll_progress(&lines, 0, 1000.0), 0.0);
        assert_eq!(plain_lrc_scroll_progress(&lines, 0, 1599.0), 0.0);
        assert_eq!(plain_lrc_scroll_progress(&lines, 0, 1600.0), 0.0);
        // 中点：p = 0.5 → t = (0.5-0.12)/0.76 = 0.5 → smoothstep = 0.5
        approx(plain_lrc_scroll_progress(&lines, 0, 3500.0), 0.5, 1e-5);
        // 尾 12% 起点 = start + 0.88*5000 = 5400 → 之后恒 1
        approx(plain_lrc_scroll_progress(&lines, 0, 5399.0), 1.0, 1e-3);
        assert_eq!(plain_lrc_scroll_progress(&lines, 0, 5400.0), 1.0);
        assert_eq!(plain_lrc_scroll_progress(&lines, 0, 9000.0), 1.0);
        // 单调
        let mut prev = 0.0;
        for t in [1000.0, 2000.0, 2500.0, 3000.0, 3500.0, 4000.0, 4500.0, 5000.0, 6000.0] {
            let v = plain_lrc_scroll_progress(&lines, 0, t);
            assert!(v >= prev, "t={t}: {v} < {prev}");
            prev = v;
        }
        // 越界下标 / 非有限时间
        assert_eq!(plain_lrc_scroll_progress(&lines, 9, 2000.0), 0.0);
        assert_eq!(plain_lrc_scroll_progress(&lines, 0, f64::NAN), 0.0);
    }

    #[test]
    fn plain_lrc_duration_falls_back_to_next_start_then_default() {
        let lines = vec![
            LrcLineTiming::new(1000.0, 0.0),
            LrcLineTiming::new(3000.0, 0.0),
            LrcLineTiming::new(70000.0, 0.0),
            LrcLineTiming::new(70000.0, 0.0),
        ];
        assert_eq!(plain_lrc_duration_ms(&lines, 0), 2000.0);
        assert_eq!(plain_lrc_duration_ms(&lines, 1), 20_000.0, "67s 被夹到 20s 上限");
        assert_eq!(plain_lrc_duration_ms(&lines, 2), 5000.0, "无有效结束/下一行 ⇒ 默认 5s");
        assert_eq!(plain_lrc_duration_ms(&[], 0), 5000.0);
        assert_eq!(
            plain_lrc_duration_ms(&[LrcLineTiming::new(0.0, 500.0)], 0),
            1200.0,
            "下限 1.2s"
        );
        assert_eq!(plain_lrc_effective_end_ms(&lines, 0), 3000.0);
        assert_eq!(plain_lrc_effective_end_ms(&lines, 9), 0.0);
    }

    // ---- 3. 弹簧 / 水平滚动 ----

    #[test]
    fn spring_converges_without_overshoot_for_lyric_scroll() {
        let mut s = Spring::new(SpringSpec::lyric_scroll(), 0.0, 100.0);
        let dt = 1.0 / 60.0;
        let mut max_value = 0.0f32;
        let mut settled_at = None;
        for i in 0..240 {
            s.step(dt);
            max_value = max_value.max(s.value);
            if s.is_settled() && settled_at.is_none() {
                settled_at = Some(i);
            }
        }
        assert!(settled_at.is_some(), "2 秒内应已收敛");
        assert!((s.value - 100.0).abs() < 0.05, "value = {}", s.value);
        assert!(max_value <= 100.5, "近临界阻尼不应明显过冲，max = {max_value}");
        assert!(s.is_settled());
    }

    #[test]
    fn spring_reduced_policy_snaps_immediately() {
        let mut s = Spring::with_policy(SpringSpec::lyric_scroll(), 0.0, 100.0, MotionPolicy::Reduced);
        assert_eq!(s.value, 100.0);
        assert_eq!(s.velocity, 0.0);
        s.set_target(20.0);
        assert_eq!(s.value, 20.0);
        s.step(0.016);
        assert_eq!(s.value, 20.0);
    }

    #[test]
    fn spring_handles_non_finite_and_invalid_dt() {
        let mut s = Spring::new(SpringSpec::lyric_scroll(), f32::NAN, 10.0);
        assert_eq!(s.value, 10.0);
        s.set_target(f32::NAN);
        assert_eq!(s.target, 10.0);
        s.step(f32::NAN);
        s.step(-1.0);
        s.step(0.0);
        assert_eq!(s.value, 10.0);
        s.snap_to(f32::INFINITY);
        assert_eq!(s.value, 10.0);
    }

    #[test]
    fn sanitize_spring_spec_falls_back_on_invalid_values() {
        let default = DEFAULT_TASKBAR_HORIZONTAL_SPEC;
        let spec = sanitize_spring_spec(f32::NAN, -1.0, default);
        assert_eq!(spec, default);
        let spec = sanitize_spring_spec(0.0, f32::INFINITY, default);
        assert_eq!(spec, default);
        let spec = sanitize_spring_spec(180.0, 26.0, default);
        assert_eq!(spec, SpringSpec::new(180.0, 26.0, 1.0));
        // AF 默认参数原样保留
        assert_eq!(DEFAULT_TASKBAR_SCROLL_SPEC, SpringSpec::new(165.0, 25.5, 1.0));
        assert_eq!(DEFAULT_TASKBAR_HORIZONTAL_SPEC, SpringSpec::new(140.0, 24.0, 1.0));
    }

    #[test]
    fn horizontal_scroll_snaps_on_line_change_and_clamps() {
        let mut hs = HorizontalScroll::new(DEFAULT_TASKBAR_HORIZONTAL_SPEC);
        // 首次：snap 到目标（夹到 overflow）
        approx(hs.update(500.0, 120.0, 1.0 / 60.0, true), 120.0, 1e-4);
        assert!(hs.is_settled());
        // 目标在范围内：平滑追
        let v = hs.update(80.0, 120.0, 1.0 / 60.0, false);
        assert!(v < 120.0 && v > 80.0, "v = {v}");
        // 换行归零
        assert_eq!(hs.reset(), 0.0);
        assert_eq!(hs.value(), 0.0);
        assert!(hs.is_settled());
        // 目标为负 / 非有限 ⇒ 0
        assert_eq!(hs.update(-30.0, 120.0, 1.0 / 60.0, true), 0.0);
        assert_eq!(hs.update(f32::NAN, 120.0, 1.0 / 60.0, true), 0.0);
    }

    #[test]
    fn horizontal_scroll_targets_follow_af_formulas() {
        assert_eq!(playhead_scroll_target(200.0, 100.0, 0.65, 300.0), 135.0);
        // 锚点夹到 0.5..=0.8
        assert_eq!(playhead_scroll_target(200.0, 100.0, 0.2, 300.0), 150.0);
        assert_eq!(playhead_scroll_target(200.0, 100.0, 2.0, 300.0), 120.0);
        assert_eq!(playhead_scroll_target(200.0, 100.0, f32::NAN, 300.0), 135.0);
        // 小于锚点 ⇒ 0；超过 overflow ⇒ overflow
        assert_eq!(playhead_scroll_target(30.0, 100.0, 0.65, 300.0), 0.0);
        assert_eq!(playhead_scroll_target(900.0, 100.0, 0.65, 300.0), 300.0);
        // 非有限 / 负 overflow ⇒ 0
        assert_eq!(playhead_scroll_target(f32::NAN, 100.0, 0.65, 300.0), 0.0);
        assert_eq!(playhead_scroll_target(200.0, 100.0, 0.65, -5.0), 0.0);
        // 普通 LRC 慢滚目标
        assert_eq!(plain_scroll_target(300.0, 0.5), 150.0);
        assert_eq!(plain_scroll_target(300.0, 2.0), 300.0);
        assert_eq!(plain_scroll_target(300.0, -1.0), 0.0);
        assert_eq!(plain_scroll_target(300.0, f32::NAN), 0.0);
    }

    // ---- 4. 微动效 ----

    fn taskbar_params(effect: LyricEffectConfig) -> GlyphEffectParams {
        GlyphEffectParams::for_item(effect, Rgba8::WHITE, Rgba8::rgb(128, 128, 128))
    }

    #[test]
    fn default_effect_config_matches_sweep_preset_and_has_no_micro_motion() {
        let cfg = LyricEffectConfig::default();
        assert_eq!(cfg.granularity, LyricHighlightGranularity::Char);
        assert_eq!(cfg.fill, LyricFillStyle::SharpSweep);
        assert_eq!(cfg.motion, LyricMotionStyle::None);
        assert!(!cfg.word_glow);
        assert!(!cfg.unsung_defocus);
        let eff = eval_glyph_effect(0.5, 0.5, &taskbar_params(cfg));
        assert_eq!(
            (eff.lift_px, eff.scale, eff.blur_px, eff.defocus_opacity),
            (0.0, 1.0, 0.0, 1.0)
        );
        assert!(eff.glow_outer.is_none() && eff.glow_inner.is_none());
        assert!(eff.draw_base && eff.draw_highlight);
        approx(eff.sweep_start, 0.5, 1e-6);
        assert_eq!(eff.sweep_feather, 0.0);
    }

    #[test]
    fn granularity_selects_progress_axis() {
        let mut cfg = LyricEffectConfig::from_preset(LyricWordEffectKind::FocusDepth);
        cfg.fill = LyricFillStyle::WordFade;
        // FocusDepth 的粒度是 Word：glyph_p=0.2 被忽略，取 word_p=0.8
        let params = taskbar_params(cfg);
        let eff = eval_glyph_effect(0.2, 0.8, &params);
        approx(eff.progress, 0.8, 1e-6);

        let line_cfg = LyricEffectConfig {
            granularity: LyricHighlightGranularity::Line,
            ..LyricEffectConfig::default()
        };
        let eff = eval_glyph_effect(0.2, 0.8, &taskbar_params(line_cfg));
        assert_eq!(eff.progress, 1.0);
        assert!(!eff.draw_base);
        assert!(eff.draw_highlight);
    }

    #[test]
    fn spring_lift_envelope_matches_af_taskbar_and_desktop() {
        let cfg = LyricEffectConfig {
            motion: LyricMotionStyle::SpringLift,
            spring_lift: 5.0,
            ..Default::default()
        };
        let params = taskbar_params(cfg);
        // 任务栏：lift = clamp(5*0.36=1.8, 0.8, 2.0) = 1.8
        let eff = eval_glyph_effect(0.5, 0.5, &params);
        approx(eff.lift_px, -1.8, 1e-4);
        approx(eff.scale, 1.045, 1e-4);
        // p = 1：arch=0，hold=0.18 → dy = -1.8*0.18 = -0.324
        let eff = eval_glyph_effect(1.0, 1.0, &params);
        approx(eff.lift_px, -0.324, 1e-4);
        approx(eff.scale, 1.0, 1e-4);
        // p = 0：无微抬
        let eff = eval_glyph_effect(0.0, 0.0, &params);
        approx(eff.lift_px, 0.0, 1e-4);
        approx(eff.scale, 1.0, 1e-4);
        // 桌面档：lift = 5，scale 幅度 0.09
        let mut desk = params;
        desk.is_taskbar = false;
        let eff = eval_glyph_effect(0.5, 0.5, &desk);
        approx(eff.lift_px, -5.0, 1e-4);
        approx(eff.scale, 1.09, 1e-4);
        let eff = eval_glyph_effect(1.0, 1.0, &desk);
        approx(eff.lift_px, -5.0 * 0.22, 1e-4);
    }

    #[test]
    fn gentle_scale_envelope_matches_af() {
        let cfg = LyricEffectConfig {
            motion: LyricMotionStyle::GentleScale,
            ..Default::default()
        };
        let params = taskbar_params(cfg);
        approx(eval_glyph_effect(0.0, 0.0, &params).scale, 0.94, 1e-6);
        approx(eval_glyph_effect(0.5, 0.5, &params).scale, 1.06, 1e-6);
        approx(eval_glyph_effect(1.0, 1.0, &params).scale, 1.0, 1e-6);
        let mut desk = params;
        desk.is_taskbar = false;
        approx(eval_glyph_effect(0.5, 0.5, &desk).scale, 1.11, 1e-6);
        // line_scale 会乘进来并夹到 1.25
        let mut scaled = params;
        scaled.line_scale = 1.1;
        approx(eval_glyph_effect(0.5, 0.5, &scaled).scale, 1.1 * 1.06, 1e-4);
        scaled.line_scale = 2.0;
        approx(eval_glyph_effect(0.5, 0.5, &scaled).scale, MAX_GLYPH_SCALE, 1e-6);
    }

    #[test]
    fn unsung_defocus_envelope_and_opacity_modulation() {
        let cfg = LyricEffectConfig {
            unsung_defocus: true,
            inactive_blur: 1.9,
            ..Default::default()
        };
        let params = taskbar_params(cfg);
        let eff = eval_glyph_effect(0.0, 0.0, &params);
        assert_eq!(eff.blur_px, 1.4);
        approx(eff.defocus_opacity, 0.52, 1e-6);
        // 未唱基础层 alpha = color.a(255) * base_alpha_factor(1) * 0.52 = 133
        assert_eq!(eff.base_color.a, 133);
        assert!(!eff.draw_highlight);
        assert!(eff.draw_base);

        let eff = eval_glyph_effect(0.5, 0.5, &params);
        assert_eq!(eff.blur_px, 0.0);
        assert_eq!(eff.defocus_opacity, 1.0);
        assert_eq!(eff.base_color.a, 255);
        assert_eq!(eff.highlight_color.a, 255);

        let eff = eval_glyph_effect(1.0, 1.0, &params);
        assert_eq!(eff.blur_px, 0.2);
        approx(eff.defocus_opacity, 0.90, 1e-6);
        assert!(!eff.draw_base);
        assert_eq!(eff.highlight_color.a, (255.0 * 0.90f32).round() as u8);

        // 桌面档失焦半径更大
        let mut desk = params;
        desk.is_taskbar = false;
        assert_eq!(eval_glyph_effect(0.0, 0.0, &desk).blur_px, 2.1);
        assert_eq!(eval_glyph_effect(1.0, 1.0, &desk).blur_px, 0.35);
    }

    #[test]
    fn reduced_motion_disables_motion_defocus_and_glow() {
        let mut cfg = LyricEffectConfig::from_preset(LyricWordEffectKind::LuminousGlow);
        cfg.motion = LyricMotionStyle::SpringLift;
        cfg.unsung_defocus = true;
        let mut params = taskbar_params(cfg);
        params.reduced_motion = true;
        let eff = eval_glyph_effect(0.0, 0.0, &params);
        assert_eq!(
            (eff.lift_px, eff.scale, eff.blur_px, eff.defocus_opacity),
            (0.0, 1.0, 0.0, 1.0)
        );
        assert!(eff.glow_outer.is_none() && eff.glow_inner.is_none());
        let eff = eval_glyph_effect(0.5, 0.5, &params);
        assert!(eff.glow_outer.is_none());
        assert_eq!(eff.lift_px, 0.0);
    }

    #[test]
    fn glow_envelope_matches_af_and_respects_high_contrast() {
        let cfg = LyricEffectConfig::from_preset(LyricWordEffectKind::LuminousGlow);
        let params = taskbar_params(cfg);
        // p=0：权重 0 → 无辉光
        assert!(eval_glyph_effect(0.0, 0.0, &params).glow_outer.is_none());
        // p=0.5：sin=1 → weight=1.2；radius=23 → outer sigma min(23*0.70=16.1, 16)=16
        let eff = eval_glyph_effect(0.5, 0.5, &params);
        let outer = eff.glow_outer.expect("mid sweep 应有外辉光");
        let inner = eff.glow_inner.expect("mid sweep 应有内辉光");
        approx(outer.sigma_px, 16.0, 1e-4);
        approx(inner.sigma_px, 23.0 * 0.16, 1e-4);
        // outer alpha = 255 * (1*1*1.2*0.75*0.95).clamp(0,1) = 255*0.855 = 218
        assert_eq!(outer.color.a, 218);
        // inner alpha = 255 * (1.2*0.75*1.0).clamp(0,1) = 229.5 → 230
        assert_eq!(inner.color.a, 230);

        // p=1：weight 0.72 → outer alpha = 255*0.72*0.75*0.95 = 130.8 → 131
        let eff = eval_glyph_effect(1.0, 1.0, &params);
        assert_eq!(eff.glow_outer.expect("唱完仍有外辉光").color.a, 131);

        // 浅色主题系数：outer 0.72 / inner 0.88
        let mut light = params;
        light.is_dark = false;
        let eff = eval_glyph_effect(0.5, 0.5, &light);
        assert_eq!(
            eff.glow_outer.unwrap().color.a,
            (255.0 * 1.2f32 * 0.75 * 0.72).clamp(0.0, 255.0).round() as u8
        );

        // 高对比 / 未开启 word_glow ⇒ 无辉光
        let mut hc = params;
        hc.high_contrast = true;
        assert!(eval_glyph_effect(0.5, 0.5, &hc).glow_outer.is_none());
        let mut off = params;
        off.effect.word_glow = false;
        assert!(eval_glyph_effect(0.5, 0.5, &off).glow_outer.is_none());
        // 失焦开启且未唱时（defocus_blur > 0.01）不画辉光
        let mut defocus = params;
        defocus.effect.unsung_defocus = true;
        assert!(eval_glyph_effect(0.0, 0.0, &defocus).glow_outer.is_none());
    }

    #[test]
    fn sweep_fill_modes_produce_expected_layers_and_colors() {
        // SharpSweep 中间态：两层都画，高亮 alpha=255
        let cfg = LyricEffectConfig {
            fill: LyricFillStyle::SharpSweep,
            ..Default::default()
        };
        let eff = eval_glyph_effect(0.5, 0.5, &taskbar_params(cfg));
        assert!(eff.draw_base && eff.draw_highlight);
        assert_eq!(eff.base_color, Rgba8::rgb(128, 128, 128));
        assert_eq!(eff.highlight_color, Rgba8::WHITE);

        // 未唱 / 已唱端点的 draw 开关（零多余 draw 语义）
        let eff = eval_glyph_effect(0.0, 0.0, &taskbar_params(cfg));
        assert!(eff.draw_base && !eff.draw_highlight);
        let eff = eval_glyph_effect(1.0, 1.0, &taskbar_params(cfg));
        assert!(!eff.draw_base && eff.draw_highlight);
        assert_eq!(eff.sweep_start, 1.0);

        // SoftFeather：羽化 0.45
        let cfg = LyricEffectConfig {
            fill: LyricFillStyle::SoftFeather,
            ..Default::default()
        };
        let eff = eval_glyph_effect(0.5, 0.5, &taskbar_params(cfg));
        approx(eff.sweep_feather, 0.45, 1e-6);
        approx(eff.sweep_start, 0.5, 1e-6);

        // WordFade：单层混色 base→highlight；p=0.5 时 (128,128,128) 与白混 ⇒ ~(192,192,192)
        let cfg = LyricEffectConfig {
            fill: LyricFillStyle::WordFade,
            ..Default::default()
        };
        let eff = eval_glyph_effect(0.5, 0.5, &taskbar_params(cfg));
        assert!(!eff.draw_base && eff.draw_highlight);
        // 128×0.5 + 255×0.5 = 191.5 → round 192
        assert_eq!(eff.highlight_color, Rgba8::rgb(192, 192, 192));
        assert_eq!(eff.sweep_start, 1.0);
        assert_eq!(eff.sweep_feather, 0.0);
        // WordFade 端点：未唱 base 色、已唱 highlight 色
        let eff = eval_glyph_effect(0.0, 0.0, &taskbar_params(cfg));
        assert_eq!(eff.highlight_color, Rgba8::rgb(128, 128, 128));
        let eff = eval_glyph_effect(1.0, 1.0, &taskbar_params(cfg));
        assert_eq!(eff.highlight_color, Rgba8::WHITE);
    }

    #[test]
    fn sanitizes_non_finite_effect_parameters() {
        let mut cfg = LyricEffectConfig::from_preset(LyricWordEffectKind::SpringLift);
        cfg.spring_lift = f32::NAN;
        cfg.glow_radius = f32::NAN;
        cfg.glow_strength = f32::NAN;
        let eff = eval_glyph_effect(0.5, 0.5, &taskbar_params(cfg));
        approx(eff.lift_px, -1.8, 1e-4);
        // 非有限 line_scale / opacity / base_alpha_factor 的安全回退
        let mut params = taskbar_params(cfg);
        params.line_scale = f32::NAN;
        params.line_opacity = f32::NAN;
        params.base_alpha_factor = f32::NAN;
        let eff = eval_glyph_effect(0.5, 0.5, &params);
        approx(eff.scale, 1.045, 1e-4);
        assert_eq!(eff.base_color.a, 0, "非有限 line_opacity 按 0（AF scale_alpha 口径）");
        assert_eq!(eff.highlight_color.a, 0);
    }

    // ---- 5. 景深 / 边缘淡出 ----

    #[test]
    fn focus_depth_targets_match_af() {
        let t0 = focus_depth_target(0, 1.9);
        assert_eq!((t0.scale, t0.opacity, t0.glow, t0.blur_px), (1.10, 1.0, 1.0, 0.0));
        let t1 = focus_depth_target(1, 1.9);
        approx(t1.scale, 0.94, 1e-6);
        approx(t1.opacity, 0.62, 1e-6);
        assert_eq!(t1.glow, 0.0);
        approx(t1.blur_px, 1.9 * 0.72, 1e-4);
        let t2 = focus_depth_target(2, 1.9);
        approx(t2.scale, 0.86, 1e-6);
        approx(t2.opacity, 0.44, 1e-6);
        approx(t2.blur_px, 1.9 * 1.15, 1e-4);
        let t3 = focus_depth_target(3, 1.9);
        approx(t3.opacity, 0.34, 1e-6);
        approx(t3.blur_px, 1.9 * 1.5, 1e-4);
        // base_blur = 0 ⇒ 无模糊
        assert_eq!(focus_depth_target(1, 0.0).blur_px, 0.0);
        assert_eq!(focus_depth_target(1, -1.0).blur_px, 0.0);
        assert_eq!(focus_depth_target(1, f32::NAN).blur_px, 0.0);
    }

    #[test]
    fn edge_fade_alpha_fades_at_viewport_edges() {
        // bounds_h = 200 → fade_h = clamp(44, 24, 56) = 44
        assert_eq!(edge_fade_alpha(200.0, 0.0), 0.0);
        assert_eq!(edge_fade_alpha(200.0, 44.0), 1.0);
        approx(edge_fade_alpha(200.0, 22.0), 0.5, 1e-5);
        assert_eq!(edge_fade_alpha(200.0, 100.0), 1.0);
        approx(edge_fade_alpha(200.0, 200.0 - 22.0), 0.5, 1e-5);
        assert_eq!(edge_fade_alpha(200.0, 200.0), 0.0);
        // 极小高度：fade_h 夹到 24 → 中心仍为 1
        assert_eq!(edge_fade_alpha(60.0, 30.0), 1.0);
        // 极矮：fade_h 夹到 24，上下淡出带重叠时中心也略小于 1（AF 原公式）
        approx(edge_fade_alpha(40.0, 20.0), 0.857_338_8, 1e-5);
        // 非有限 / 非正高度 ⇒ 1（不把整行乘 0）
        assert_eq!(edge_fade_alpha(0.0, 10.0), 1.0);
        assert_eq!(edge_fade_alpha(f32::NAN, 10.0), 1.0);
        assert_eq!(edge_fade_alpha(200.0, f32::NAN), 1.0);
    }

    // ---- 6. 按需唤醒 ----

    #[test]
    fn next_wake_delay_picks_earliest_future_target_and_clamps() {
        let lines = vec![
            LrcLineTiming::new(0.0, 1000.0),
            LrcLineTiming::new(3000.0, 4000.0),
            LrcLineTiming::new(9000.0, 10000.0),
        ];
        // word 1500、pan 1200、下一行 3000：最小正差 = 200
        assert_eq!(
            compute_next_wake_delay_ms(&lines, 0, 1000.0, Some(1500.0), Some(1200.0)),
            Some(200)
        );
        // 只有下一行 3000：2000
        assert_eq!(compute_next_wake_delay_ms(&lines, 0, 1000.0, None, None), Some(2000));
        // 已过目标不计：playback 1200 → 只有下一行 1800
        assert_eq!(
            compute_next_wake_delay_ms(&lines, 0, 1200.0, Some(1200.0), None),
            Some(1800)
        );
        // 向上取整 + 下限 16
        assert_eq!(
            compute_next_wake_delay_ms(&lines, 0, 1000.0, Some(1000.5), None),
            Some(16)
        );
        // 上限 60s（最后一行之后没有更近的下一行目标）
        assert_eq!(
            compute_next_wake_delay_ms(&lines, 2, 0.0, Some(1_000_000.0), None),
            Some(MAX_WAKE_DELAY_MS)
        );
        // 无未来目标 / 非有限播放时间 ⇒ None
        assert_eq!(compute_next_wake_delay_ms(&lines, 2, 5000.0, None, None), None);
        assert_eq!(
            compute_next_wake_delay_ms(&lines, 0, f64::NAN, Some(1500.0), None),
            None
        );
        assert_eq!(
            compute_next_wake_delay_ms(&lines, 0, 1000.0, Some(f64::NAN), Some(f64::INFINITY)),
            Some(2000)
        );
    }

    #[test]
    fn word_sweep_activity_and_first_start() {
        let spans = vec![
            LyricWordSpan::new(0, 2, 1000.0, 2000.0),
            LyricWordSpan::new(2, 4, 3000.0, 4000.0),
        ];
        assert_eq!(first_word_start_ms(&spans), Some(1000.0));
        assert_eq!(first_word_start_ms(&[]), None);
        assert!(has_active_word_sweep(&spans, 1500.0, false, true));
        assert!(
            has_active_word_sweep(&spans, 2500.0, false, true),
            "段间空档仍属于 [min_start, max_end)"
        );
        assert!(!has_active_word_sweep(&spans, 4000.0, false, true));
        assert!(!has_active_word_sweep(&spans, 999.0, false, true));
        assert!(!has_active_word_sweep(&spans, 1500.0, true, true), "减少动效");
        assert!(!has_active_word_sweep(&spans, 1500.0, false, false), "未开逐字");
        assert!(!has_active_word_sweep(&spans, f64::NAN, false, true));
        assert!(!has_active_word_sweep(&[], 1500.0, false, true));
    }

    // ---- 7. 自动对比度 ----

    #[test]
    fn contrast_ratio_matches_wcag_extremes() {
        let ratio = contrast_ratio(Rgba8::WHITE, Rgba8::BLACK);
        assert!((ratio - 21.0).abs() < 1e-6, "ratio = {ratio}");
        assert_eq!(contrast_ratio(Rgba8::WHITE, Rgba8::WHITE), 1.0);
        // 对称性 + 忽略 alpha
        let a = Rgba8::rgb(0x77, 0x33, 0x11);
        let b = Rgba8::rgb(0xEE, 0xDD, 0xCC);
        assert!((contrast_ratio(a, b) - contrast_ratio(b, a)).abs() < 1e-9);
        assert!((contrast_ratio(a, b) - contrast_ratio(a.with_alpha(10), b)).abs() < 1e-9);
    }

    fn dark_input() -> LyricColorInput {
        LyricColorInput {
            surface: Rgba8::rgb(0x1B, 0x1B, 0x1F),
            foreground: Rgba8::WHITE,
            accent: Rgba8::rgb(0x20, 0x20, 0x20),
            muted: Rgba8::rgb(0xB0, 0xB0, 0xB0),
            dark: true,
        }
    }

    #[test]
    fn auto_color_raises_low_contrast_accent_to_at_least_4_5() {
        let input = dark_input();
        let colors = resolve_lyric_colors(&input, true, None, None, false);
        let ratio = contrast_ratio(colors.highlight, input.surface);
        assert!(
            ratio >= 4.5,
            "自动对比度的高亮色必须 ≥ 4.5:1，实际 {ratio}（{:?}）",
            colors.highlight
        );
        // 低对比强调色被向 fg 混到 t=0.5（0x90）才达标
        assert_eq!(colors.highlight, Rgba8::rgb(144, 144, 144));
        assert_eq!(colors.base, input.muted);
        // 深色主题：glow = blend(hi, fg, 0.25)
        assert_eq!(colors.glow, blend_rgb(colors.highlight, input.foreground, 0.25));
    }

    #[test]
    fn auto_color_keeps_high_contrast_accent_and_light_theme_glow() {
        let mut input = dark_input();
        input.accent = Rgba8::rgb(0xFF, 0xD0, 0x70);
        let colors = resolve_lyric_colors(&input, true, None, None, false);
        assert_eq!(colors.highlight, blend_rgb(input.accent, input.foreground, 0.15));
        assert!(contrast_ratio(colors.highlight, input.surface) >= 4.5);
        // 浅色主题：glow = highlight
        input.dark = false;
        let colors_light = resolve_lyric_colors(&input, true, None, None, false);
        assert_eq!(colors_light.glow, colors_light.highlight);
    }

    #[test]
    fn high_contrast_and_manual_color_paths() {
        let input = dark_input();
        let hc = resolve_lyric_colors(&input, true, None, None, true);
        assert_eq!(hc.highlight, input.foreground);
        assert_eq!(hc.base, input.foreground);
        assert_eq!(hc.glow, input.foreground);

        // 关闭自动对比度：自定义优先，否则 accent / muted，glow = highlight
        let manual = resolve_lyric_colors(&input, false, None, None, false);
        assert_eq!(manual.highlight, input.accent);
        assert_eq!(manual.base, input.muted);
        assert_eq!(manual.glow, input.accent);
        let custom = resolve_lyric_colors(
            &input,
            false,
            Some(Rgba8::rgb(1, 2, 3)),
            Some(Rgba8::rgb(4, 5, 6)),
            false,
        );
        assert_eq!(custom.highlight, Rgba8::rgb(1, 2, 3));
        assert_eq!(custom.base, Rgba8::rgb(4, 5, 6));
        assert_eq!(custom.glow, Rgba8::rgb(1, 2, 3));
    }

    #[test]
    fn ensure_contrast_raises_any_color_to_threshold() {
        let surface = Rgba8::rgb(0x1B, 0x1B, 0x1F);
        let dim = Rgba8::rgb(0x30, 0x30, 0x30);
        assert!(contrast_ratio(dim, surface) < 4.5);
        let fixed = ensure_contrast(dim, surface, 4.5);
        assert!(contrast_ratio(fixed, surface) >= 4.5);
        // 已达标原样返回
        assert_eq!(ensure_contrast(Rgba8::WHITE, surface, 4.5), Rgba8::WHITE);
        // 浅底也能压暗到黑
        let light_surface = Rgba8::rgb(0xF0, 0xF0, 0xF0);
        let fixed = ensure_contrast(Rgba8::rgb(0xE0, 0xE0, 0xE0), light_surface, 4.5);
        assert!(contrast_ratio(fixed, light_surface) >= 4.5);
    }

    #[test]
    fn blend_rgb_matches_af_and_clamps() {
        assert_eq!(blend_rgb(Rgba8::BLACK, Rgba8::WHITE, 0.5), Rgba8::rgb(128, 128, 128));
        assert_eq!(blend_rgb(Rgba8::BLACK, Rgba8::WHITE, 0.0), Rgba8::BLACK);
        assert_eq!(blend_rgb(Rgba8::BLACK, Rgba8::WHITE, 1.0), Rgba8::WHITE);
        assert_eq!(blend_rgb(Rgba8::BLACK, Rgba8::WHITE, 5.0), Rgba8::WHITE);
        assert_eq!(blend_rgb(Rgba8::BLACK, Rgba8::WHITE, f32::NAN), Rgba8::BLACK);
        assert_eq!(blend_rgb(Rgba8::rgba(1, 2, 3, 0), Rgba8::rgba(9, 9, 9, 0), 1.0).a, 255);
    }

    // ---- 8. 矮槽三级压缩 ----

    fn slot(y: i32, h: i32) -> Rect {
        Rect::from_xywh(0, y, 360, h)
    }

    #[test]
    fn compact_row_metrics_full_when_natural_rows_fit() {
        let m = compute_compact_row_metrics(slot(0, 48), 20.0, 14.0, 2.0, 0.0, 0.0);
        assert_eq!(m.level, CompactLevel::Full);
        assert!(m.fits_two_rows);
        assert_eq!(m.primary_lh, 25.0); // ceil(20*1.24)
        assert_eq!(m.secondary_lh, 18.0); // ceil(14*1.24)
        assert_eq!(m.effective_gap, 2.0);
        assert_eq!(m.usable_h, 45.0);
        assert_eq!(m.content_top, 2.0);
        // 14/20 = 0.7 但 AF 夹到 0.72..=1.0
        approx(m.secondary_ratio, 0.72, 1e-6);
        // 双行在槽内
        assert!(m.row1_y - m.primary_lh * 0.5 >= 0.0);
        assert!(m.row2_y + m.secondary_lh * 0.5 <= 48.0);
        // 实测行高大于自然行高时取实测（槽高 60 才放得下 27 + 2 + 19）
        let m = compute_compact_row_metrics(slot(0, 60), 20.0, 14.0, 2.0, 27.0, 19.0);
        assert_eq!(m.primary_lh, 27.0);
        assert_eq!(m.secondary_lh, 19.0);
        assert_eq!(m.level, CompactLevel::Full);
    }

    #[test]
    fn compact_row_metrics_tightens_gap_second_level() {
        // usable = 45；自然行高 24 + 18 = 42，gap=4 时 46 > 45，42 <= 45 ⇒ 收紧行距
        let m = compute_compact_row_metrics(slot(0, 48), 19.0, 14.0, 4.0, 24.0, 18.0);
        assert_eq!(m.level, CompactLevel::TightGap);
        assert!(m.fits_two_rows);
        assert_eq!(m.primary_lh, 24.0);
        assert_eq!(m.secondary_lh, 18.0);
        assert_eq!(m.effective_gap, 3.0);
    }

    #[test]
    fn compact_row_metrics_compresses_line_heights_third_level() {
        // 槽高 42 ⇒ usable = 39；primary 20（nat 25, min 22）、secondary 14（nat 18, min 15.4）
        let m = compute_compact_row_metrics(slot(0, 42), 20.0, 14.0, 2.0, 0.0, 0.0);
        assert_eq!(m.level, CompactLevel::Compressed);
        assert!(m.fits_two_rows);
        assert_eq!(m.effective_gap, 0.0);
        // t = (39 - 37.4) / (43 - 37.4) = 1.6 / 5.6 ≈ 0.2857
        let t = (39.0 - 37.4) / (43.0 - 37.4);
        approx(m.primary_lh, 22.0 + 3.0 * t, 1e-3);
        approx(m.secondary_lh, 15.4 + 2.6 * t, 1e-3);
        assert!(m.primary_lh >= 22.0 && m.primary_lh <= 25.0);
        assert!(m.secondary_lh >= 15.4 && m.secondary_lh <= 18.0);
        // 两行都在槽内
        assert!(m.row1_y - m.primary_lh * 0.5 >= 0.0);
        assert!(m.row2_y + m.secondary_lh * 0.5 <= 42.0);
    }

    #[test]
    fn compact_row_metrics_single_row_when_below_minimum() {
        // 槽高 30 ⇒ usable = 27；最小行高和 22+15.4 = 37.4 > 27 ⇒ 只留主行
        let m = compute_compact_row_metrics(slot(0, 30), 20.0, 14.0, 2.0, 0.0, 0.0);
        assert_eq!(m.level, CompactLevel::SingleRow);
        assert!(!m.fits_two_rows);
        assert_eq!(m.primary_lh, 25.0);
        approx(m.secondary_lh, 15.4, 1e-4);
        assert_eq!(m.effective_gap, 0.0);
        // 极窄槽：主行不大于 usable
        let m = compute_compact_row_metrics(slot(0, 10), 20.0, 14.0, 2.0, 0.0, 0.0);
        assert!(m.primary_lh <= m.usable_h);
        assert_eq!(m.level, CompactLevel::SingleRow);
    }

    #[test]
    fn compact_row_metrics_row_order_and_safe_area() {
        // 在所有能放下双行的档位里 row1 在 row2 上方，且不越界
        for h in [48, 46, 44, 42, 40, 38, 60, 80] {
            let m = compute_compact_row_metrics(slot(10, h), 20.0, 14.0, 2.0, 0.0, 0.0);
            if m.fits_two_rows {
                assert!(m.row1_y < m.row2_y, "h={h}: {} < {}", m.row1_y, m.row2_y);
                assert!(m.row1_y - m.primary_lh * 0.5 >= 10.0 - 0.5, "h={h}");
                assert!(m.row2_y + m.secondary_lh * 0.5 <= 10.0 + h as f32 + 0.5, "h={h}");
            }
            assert!(m.row1_y.is_finite() && m.row2_y.is_finite());
            assert!(m.above_y < m.row1_y && m.below_y > m.row2_y);
        }
        // 非有限输入不产生 NaN / panic
        let m = compute_compact_row_metrics(slot(0, 48), f32::NAN, f32::INFINITY, f32::NAN, f32::NAN, f32::NAN);
        assert!(m.row1_y.is_finite() && m.row2_y.is_finite());
        assert!(m.primary_lh.is_finite() && m.secondary_lh.is_finite());
    }
}
