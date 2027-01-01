// SPDX-License-Identifier: GPL-3.0-only
//! 批次 2 频谱六样式绘制（[`SpectrumStyle`]）：柱状 / 波形 / 像素柱 / 镜像 / 圆点 / 面积。
//!
//! # 单一入口
//!
//! [`draw_spectrum`] 吃一份 [`SpectrumPaint`]（矩形、`Bars`、`SpectrumConfig`、主题、
//! 封面主色、DPI、动效档），直接往 `Scene` 里追加顶点。它**不**持有任何跨帧状态、
//! **不**分配 GPU 资源、**不**阻塞 —— 每帧根据当前 `config.style` 现算，所以六种样式
//! 可以即时切换，下一帧就换形状，不会清零 `bars`、不会闪。
//!
//! `config.enabled` 由调用方（`session::should_draw_spectrum`）负责判定；本模块只管画。
//!
//! # 几何口径（与旧 `draw_bars` / `draw_bars_area` 一致）
//!
//! - `vertical = rect.h >= rect.w`：竖排任务栏（左/右）频谱，柱沿 y 排列、沿 +x 从
//!   `rect.x`（左缘）向右生长；
//! - 否则为横排（上/下）：柱沿 x 排列、沿 −y 从 `rect.y + rect.h`（底缘）向上生长。
//!
//! 这样 [`SpectrumStyle::Area`] 在默认配置（高度 100%、深色主题、`Foreground` 取色）
//! 下与旧 `session::draw_bars_area` 的顶点**逐条一致**（默认几何直接复刻旧实现）。
//!
//! # 显示高度（`height_percent`）
//!
//! 生长轴可用跨度 = `round(生长轴全长 × percent / 100)`，`percent` 夹到
//! `[SPECTRUM_HEIGHT_MIN_PERCENT, SPECTRUM_HEIGHT_MAX_PERCENT]`（30..=100）。
//! 所有样式都只在这段跨度内伸展：百分比起作用时，四种方向、所有样式的最远伸展
//! 都随百分比单调（`100 > 50 > 30`）；镜像样式的跨度以矩形生长轴中线为中心对称。
//! 面积样式在 100% 时 `grow == 生长轴全长`，与旧算法完全同参。
//!
//! # 取色
//!
//! [`resolve_rgb`] / [`resolve_color`] 是纯函数：
//! - `Foreground`：永远取 `theme.text_primary` 的 RGB（忽略传入的封面主色）；
//! - `Cover`：`cover_accent` 为 `Some(rgb)` 且 `rgb != [0, 0, 0]` 时用封面主色，
//!   否则（`None`、或 `[0, 0, 0]` 这种「取色失败的哨兵」）回落 `theme.text_primary` 的 RGB。
//!
//! 返回的 `Rgba8` 是不透明的 RGB 种子（`a = 255`）；逐图元的 alpha 由
//! `bar_alpha_with_base(level, base_alpha)` 统一给出（动效降级档把基线抬满，语义与旧
//! 柱/面积一致）。
//!
//! # 边界纪律
//!
//! 所有顶点由本模块夹在 `rect` 内、全部为有限值（NaN 电平按 0、±INF 按 clamp 饱和）。
//! 静音（电平与峰值全 0）、空 `bars`（`count == 0`）、零/负尺寸矩形、过小矩形都安全：
//! 画不下的原语直接不画，绝不越界。风格内部是按图元数量线性开销的纯 CPU 顶点生成，
//! 每帧顶点量级：面积约 1.1k（满幅）~1.7k（带羽化）、波形约 0.6k、柱状约 0.5k、
//! 镜像约 0.7k、圆点约 1.6k~2.5k（按点径分段，小点省顶点）、像素柱约 0.3k ——
//! 全部远低于一帧预算。柱状/镜像只画实时电平，不画峰值帽（`Bars::peaks` 只读不参与几何）。

use meowody_audio::Bars;
use meowody_core::appearance::{
    BAR_BASE_ALPHA, BAR_FULL_ALPHA, BAR_TOP_RADIUS_MAX_EPX, MotionTier, bar_alpha_with_base, bar_base_alpha_for,
};
use meowody_core::{
    Orientation, PhysicalEdge, Rect, SpectrumColorSource, SpectrumConfig, SpectrumStyle, TaskbarEdge, dpi_or_base,
    px_from_epx,
};
use meowody_render::{BarEnd, Rgba8, Scene, Theme};

/// 取色失败时封面主色的哨兵值（[`resolve_rgb`] 把全黑视作无效并回落前景色）。
pub const INVALID_COVER_ACCENT: [u8; 3] = [0, 0, 0];

/// 绘制一次频谱所需的全部输入（一次性快照；不含任何跨帧状态）。
///
/// `SpectrumConfig` 是 `Copy` 的，调用方直接拷当前生效配置即可：
/// `config: self.applied_config.spectrum`。
#[derive(Debug, Clone, Copy)]
pub struct SpectrumPaint<'a> {
    /// 布局给出的频谱矩形（物理像素，屏幕朝向坐标；四向差异已被布局吸收）。
    pub rect: Rect,
    /// 当前频谱数据（`Bars::level` / `Bars::peak`，只读；本模块不会修改它）。
    pub bars: &'a Bars,
    /// 当前生效的频谱配置（只读 `style` / `height_percent` / `color_source`）。
    pub config: SpectrumConfig,
    /// 当前主题（只读 `text_primary` 的 RGB）。
    pub theme: Theme,
    /// 封面主色；`None` 或 `Some([0, 0, 0])` 时在 `Cover` 取色下回落前景色。
    pub cover_accent: Option<[u8; 3]>,
    /// 批次 8 三修复之二：`Foreground` 来源的显式 RGB 覆盖（歌词「已唱」配置色）。
    /// 优先级：本覆盖 > `theme.text_primary`；`Cover` 来源不受影响。
    pub foreground_rgb: Option<[u8; 3]>,
    /// 当前 DPI（0 按 96 兜底）。
    pub dpi: u32,
    /// 动效档（决定柱体 alpha 基线；不参与峰值帽 —— 柱状/镜像不画峰值帽）。
    pub tier: MotionTier,
    /// v2.1 §3.3：任务栏物理边（四边基线：Bottom/Top/Left/Right）。
    pub edge: TaskbarEdge,
}

/// [`draw_spectrum`] 返回的一次绘制统计（便于接线诊断与单测断言）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpectrumDrawStats {
    /// 本次实际追加到 `Scene::vertices` 的顶点数。
    pub vertices: usize,
    /// 本次发出的逻辑图元数量（柱 / 波形段 / 像素块 / 圆点 / 面积段）。
    pub primitives: usize,
    /// 生长轴可用跨度（像素，已应用高度百分比与 clamp）；矩形为空时为 0。
    pub growth_px: i32,
    /// 实际几何沿生长轴的最大伸展（像素，由本次写出的顶点反算）：
    /// 普通样式 = 离基线最远距离；`Mirror` = 两侧合计跨度（2 × 离中线最远距离）。
    pub max_extent_px: i32,
    /// 解析后的基色 RGB（与图元顶点色相乘前的色相）。
    pub color: [u8; 3],
}

/// 封面主色是否可用：`None` 与全黑 [`INVALID_COVER_ACCENT`] 视作取色失败。
pub fn is_usable_cover_accent(rgb: [u8; 3]) -> bool {
    rgb != INVALID_COVER_ACCENT
}

/// 解析频谱基色（RGB）。纯函数，不碰 `Scene` / 全局状态。
///
/// - `Foreground`：`theme.text_primary` 的 RGB（忽略 `cover_accent`）；
/// - `Cover`：有效的 `cover_accent`，否则回落 `theme.text_primary` 的 RGB。
pub fn resolve_rgb(theme: &Theme, cover_accent: Option<[u8; 3]>, source: SpectrumColorSource) -> [u8; 3] {
    let fg = [theme.text_primary.r, theme.text_primary.g, theme.text_primary.b];
    match source {
        SpectrumColorSource::Foreground => fg,
        SpectrumColorSource::Cover => match cover_accent {
            Some(rgb) if is_usable_cover_accent(rgb) => rgb,
            _ => fg,
        },
    }
}

/// [`resolve_rgb`] 的不透明 `Rgba8` 版本（`a = 255`；逐图元 alpha 绘制时再乘）。
pub fn resolve_color(theme: &Theme, cover_accent: Option<[u8; 3]>, source: SpectrumColorSource) -> Rgba8 {
    let [r, g, b] = resolve_rgb(theme, cover_accent, source);
    Rgba8::rgb(r, g, b)
}

/// 批次 8 三修复之二：`foreground_rgb` 显式覆盖的基色解析。
///
/// 优先级（仅 `Foreground` 来源）：
/// 1. `foreground_rgb` 有值 ⇒ 用它（歌词「已唱」配置色，用户改歌词颜色时频谱同变）；
/// 2. 否则走 [`resolve_rgb`]（`theme.text_primary`）。
///
/// `Cover` 来源不受影响，始终走 [`resolve_rgb`] 的封面主色/回落。
pub fn resolve_rgb_with_fg(
    theme: &Theme,
    cover_accent: Option<[u8; 3]>,
    source: SpectrumColorSource,
    foreground_rgb: Option<[u8; 3]>,
) -> [u8; 3] {
    if source == SpectrumColorSource::Foreground
        && let Some(rgb) = foreground_rgb
    {
        return rgb;
    }
    resolve_rgb(theme, cover_accent, source)
}

/// 画一帧频谱。见模块文档。
///
/// 无状态：同样的 `paint` 永远生成同样的顶点序列，与上一帧画的是哪种样式无关。
/// 调用方清空 `scene`（`scene.clear()`）后直接调用；返回值仅用于诊断/测试，可忽略。
pub fn draw_spectrum(scene: &mut Scene, paint: &SpectrumPaint<'_>) -> SpectrumDrawStats {
    // 批次 8 三修复之二：`Foreground` 来源优先跟歌词「已唱」配置色。
    let rgb = resolve_rgb_with_fg(
        &paint.theme,
        paint.cover_accent,
        paint.config.color_source,
        paint.foreground_rgb,
    );
    let base = Rgba8::rgb(rgb[0], rgb[1], rgb[2]);
    let dpi = dpi_or_base(paint.dpi);
    let rect = paint.rect;
    let mut stats = SpectrumDrawStats {
        color: rgb,
        ..SpectrumDrawStats::default()
    };
    if rect.w <= 0 || rect.h <= 0 {
        return stats;
    }
    let vertical = paint.edge.orientation() == Orientation::Vertical;
    let total = if vertical { rect.h } else { rect.w };
    let grow_full = if vertical { rect.w } else { rect.h };
    if total <= 0 || grow_full <= 0 {
        return stats;
    }
    let grow = growth_px(grow_full, paint.config.height_percent);
    stats.growth_px = grow;
    // 柱数上限以真实数组长度为准（`Bars::level` 越界会返回 0，这里只防 count 异常偏大）。
    let count = (paint.bars.count as usize)
        .min(paint.bars.levels.len())
        .min(paint.bars.peaks.len());
    if count == 0 || grow <= 0 {
        return stats;
    }
    let levels: Vec<f32> = (0..count).map(|i| sane_level(paint.bars.level(i))).collect();
    // 批次 5：峰值序列同样清洗（夹 0..=1、去 NaN），目前只有「像素柱」消费（峰值余晖）。
    let peaks: Vec<f32> = (0..count).map(|i| sane_level(paint.bars.peak(i))).collect();
    let style = paint.config.style;
    let mut painter = Painter {
        scene,
        rect,
        vertical,
        edge: paint.edge.physical_edge(),
        total,
        grow,
        count,
        dpi,
        levels,
        peaks,
        base,
        base_alpha: bar_base_alpha_for(paint.tier, BAR_BASE_ALPHA),
    };
    let before = painter.scene.vertices.len();
    let primitives = match style {
        SpectrumStyle::Bars => painter.draw_bars(),
        SpectrumStyle::Wave => painter.draw_wave(),
        SpectrumStyle::Pixels => painter.draw_pixels(),
        SpectrumStyle::Mirror => painter.draw_mirror(),
        SpectrumStyle::Dots => painter.draw_dots(),
        SpectrumStyle::Area => painter.draw_area(),
    };
    let after = painter.scene.vertices.len();
    stats.vertices = after - before;
    stats.primitives = primitives;
    let physical = paint.edge.physical_edge();
    stats.max_extent_px = measure_extent(
        painter.scene,
        before,
        rect,
        vertical,
        physical,
        style == SpectrumStyle::Mirror,
    );
    stats
}

/// 电平卫生：NaN → 0，±INF 由 `clamp` 饱和到 0/1（与 `bar_alpha_with_base` 同口径）。
fn sane_level(v: f32) -> f32 {
    if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) }
}

/// 生长轴可用跨度（像素）：`round(全长 × percent / 100)`，percent 夹到 30..=100。
///
/// v2.1 B3：算式收敛到 `meowody_core::preview::growth_px`，与诊断/预览工具共用同一份。
fn growth_px(grow_full: i32, height_percent: u8) -> i32 {
    meowody_core::preview::growth_px(grow_full, height_percent)
}

/// 像素柱静息基线刻度 alpha / 单格亮度与预览工具共用（见 `meowody_core::preview`）。
pub use meowody_core::preview::{PIXEL_BASELINE_TICK_ALPHA, pixel_cell_alpha};

/// 由本次写出的顶点反算生长轴最大伸展（见 [`SpectrumDrawStats::max_extent_px`]）。
fn measure_extent(scene: &Scene, from: usize, rect: Rect, vertical: bool, edge: PhysicalEdge, mirrored: bool) -> i32 {
    if scene.width == 0 || scene.height == 0 {
        return 0;
    }
    let w = scene.width as f32;
    let h = scene.height as f32;
    let mut max = 0.0f32;
    if vertical {
        let base = match edge {
            PhysicalEdge::Left => rect.x,
            PhysicalEdge::Right => rect.right(),
            _ => rect.x,
        } as f32;
        let center = rect.x as f32 + rect.w as f32 / 2.0;
        for v in &scene.vertices[from..] {
            let x = (v.ndc[0] + 1.0) * 0.5 * w;
            let d = if mirrored {
                (x - center).abs() * 2.0
            } else {
                (x - base).abs()
            };
            if d.is_finite() {
                max = max.max(d);
            }
        }
    } else {
        let base = match edge {
            PhysicalEdge::Bottom => (rect.y + rect.h) as f32,
            PhysicalEdge::Top => rect.y as f32,
            _ => (rect.y + rect.h) as f32,
        };
        let center = rect.y as f32 + rect.h as f32 / 2.0;
        for v in &scene.vertices[from..] {
            let y = (1.0 - v.ndc[1]) * 0.5 * h;
            let d = if mirrored {
                (y - center).abs() * 2.0
            } else {
                (y - base).abs()
            };
            if d.is_finite() {
                max = max.max(d);
            }
        }
    }
    max.max(0.0).round() as i32
}

/// 一帧的绘制上下文（一次性，无跨帧状态）。
struct Painter<'a> {
    scene: &'a mut Scene,
    rect: Rect,
    /// 任务栏朝向（Left/Right 竖排；Top/Bottom 横排）。
    vertical: bool,
    /// v2.1 §3.3：物理基线边。
    edge: PhysicalEdge,
    /// 排列轴长度（长边方向）：横排 = `rect.w`，竖排 = `rect.h`。
    total: i32,
    /// 生长轴可用跨度（已应用高度百分比）。
    grow: i32,
    count: usize,
    dpi: u32,
    levels: Vec<f32>,
    /// 峰值帽序列（`Bars::peaks`，恒 ≥ `levels`；含保持 + 延迟回落）。仅像素柱用来画余晖。
    peaks: Vec<f32>,
    /// 解析后的基色（不透明，逐图元再 with_alpha）。
    base: Rgba8,
    /// `bar_base_alpha_for(tier, BAR_BASE_ALPHA)`。
    base_alpha: u8,
}

impl Painter<'_> {
    /// 排列轴起点：横排 = `rect.x`，竖排 = `rect.y`。
    fn axis_start(&self) -> i32 {
        if self.vertical { self.rect.y } else { self.rect.x }
    }

    /// 生长轴基线（v2.1 §3.3 四边物理基线）：
    /// Bottom = rect.bottom()，Top = rect.y，Left = rect.x，Right = rect.right()。
    /// v2.1 B3：与预览工具共用 `meowody_core::preview::baseline_for`。
    fn baseline(&self) -> i32 {
        meowody_core::preview::baseline_for(self.edge, self.rect)
    }

    /// 生长方向：Left/Top 为正坐标方向（+x / +y），Bottom/Right 为负（−y / −x）。
    fn grows_positive(&self) -> bool {
        matches!(self.edge, PhysicalEdge::Left | PhysicalEdge::Top)
    }

    /// 距基线 `[d0, d0+len]` 的整段坐标区间 `(lo, hi)`（已排序）。
    fn grow_span(&self, baseline: i32, d0: i32, len: i32) -> (i32, i32) {
        let (a, b) = if self.grows_positive() {
            (baseline + d0, baseline + d0 + len)
        } else {
            (baseline - d0 - len, baseline - d0)
        };
        (a.min(b), a.max(b))
    }

    /// 把排列轴按 `count` 等分，余数摊到前 `rem` 个槽位；返回 `(起点, 槽宽)`。
    ///
    /// 与旧 `draw_bars` 相同：`step = total / count`，前 `total - step*count` 个槽位 +1；
    /// 槽位超出矩形时截断/停止 —— 柱数再多也不会越界。
    fn slots(&self) -> Vec<(i32, i32)> {
        // v2.1 B3：与预览工具共用 `meowody_core::preview::slots_for`。
        meowody_core::preview::slots_for(self.total, self.count, self.axis_start())
    }

    /// 槽位之间的缝：`step >= 4` 才留缝（否则柱会细到消失），缝宽按 DPI 从 1 Epx 换算。
    fn slot_gap(&self, step: i32) -> i32 {
        meowody_core::preview::slot_gap_for(step, self.dpi)
    }

    /// 圆角上限（Epx → Px，按 DPI 缩放）。
    fn max_radius(&self) -> i32 {
        px_from_epx(BAR_TOP_RADIUS_MAX_EPX, self.dpi).max(1)
    }

    /// 柱状：离散圆角柱，只按实时电平画（不画峰值帽；颜色/高度走新契约）。
    fn draw_bars(&mut self) -> usize {
        let step = (self.total / self.count as i32).max(1);
        let gap = self.slot_gap(step);
        let radius = (((step - gap) / 2).max(0)).min(self.max_radius());
        // 圆角尖端在远离基线的生长端。
        let end = match self.edge {
            PhysicalEdge::Bottom => BarEnd::Top,
            PhysicalEdge::Top => BarEnd::Bottom,
            PhysicalEdge::Left => BarEnd::Right,
            PhysicalEdge::Right => BarEnd::Left,
        };
        let baseline = self.baseline();
        let grow = self.grow;
        let max_len = grow;
        let slots = self.slots();
        let mut prims = 0usize;
        for (b, &(pos, adv)) in slots.iter().enumerate() {
            let level = self.levels[b];
            // 只认实时电平：即使输入带峰值，也不额外生成任何几何。
            if level <= 0.0 {
                continue;
            }
            let thick = (if adv > gap { adv - gap } else { 1 }).min(adv);
            if thick <= 0 || max_len <= 0 {
                continue;
            }
            let body_color = self.base.with_alpha(bar_alpha_with_base(level, self.base_alpha));
            let len = ((grow as f32) * level).round().clamp(0.0, grow as f32) as i32;
            let len = len.max(1).min(max_len);
            if len > 0 {
                let (lo, hi) = self.grow_span(baseline, 0, len);
                if self.vertical {
                    self.scene
                        .push_bar_rounded_at(Rect::from_xywh(lo, pos, hi - lo, thick), body_color, radius, end);
                } else {
                    self.scene
                        .push_bar_rounded_at(Rect::from_xywh(pos, lo, thick, hi - lo), body_color, radius, end);
                }
                prims += 1;
            }
        }
        prims
    }

    /// 镜像：每根柱以矩形生长轴中线为中心对称生长（上下或左右各伸一半）；
    /// 只按实时电平画，不画峰值帽。总跨度 = `round(grow × level)`，两侧等长。
    fn draw_mirror(&mut self) -> usize {
        let step = (self.total / self.count as i32).max(1);
        let gap = self.slot_gap(step);
        let maxrad = self.max_radius();
        let grow = self.grow;
        let center = if self.vertical {
            self.rect.x + self.rect.w / 2
        } else {
            self.rect.y + self.rect.h / 2
        };
        let slots = self.slots();
        let mut prims = 0usize;
        for (b, &(pos, adv)) in slots.iter().enumerate() {
            let level = self.levels[b];
            // 只认实时电平：即使输入带峰值，也不额外生成任何几何。
            if level <= 0.0 {
                continue;
            }
            let thick = (if adv > gap { adv - gap } else { 1 }).min(adv);
            if thick <= 0 {
                continue;
            }
            let len = ((grow as f32) * level).round().clamp(0.0, grow as f32) as i32;
            let len = len.max(2).min(grow);
            let half = len / 2;
            let drawn = half * 2;
            if drawn >= 2 {
                let rad = (thick.min(drawn) / 2).min(maxrad);
                let color = self.base.with_alpha(bar_alpha_with_base(level, self.base_alpha));
                if self.vertical {
                    self.scene
                        .push_round_rect(Rect::from_xywh(center - half, pos, drawn, thick), rad, color);
                } else {
                    self.scene
                        .push_round_rect(Rect::from_xywh(pos, center - half, thick, drawn), rad, color);
                }
                prims += 1;
            }
        }
        prims
    }

    /// 像素柱：低分辨率方块竖向叠柱。方块边长 ≈ 槽宽，行距含 1 Epx 缝（按 DPI 缩放），
    /// 点亮行数 = `ceil(level × 总行数)` —— 低分辨率阶梯感来自量化，不是把细柱画粗。
    ///
    /// 批次 5：像素柱增加**峰值余晖** —— 柱顶以上到 `Bars::peaks`（峰值保持 + 延迟回落）
    /// 之间逐格淡出的方块，最高一格是较亮的峰值帽；其余六种风格与取色来源、柱数不变。
    fn draw_pixels(&mut self) -> usize {
        let step = (self.total / self.count as i32).max(1);
        let gap = self.slot_gap(step);
        let grow = self.grow;
        let baseline = self.baseline();
        let vertical = self.vertical;
        let grows_pos = self.grows_positive();
        let slots = self.slots();
        // 全列统一的行网格：方块边长 = 最窄槽宽（step - gap），保证每列行距一致。
        let cell_ref = (step - gap).max(1);
        let vgap = gap.min(cell_ref.saturating_sub(1));
        let mut rows = (grow + vgap) / (cell_ref + vgap);
        // 放不下一行时退化为一整块矮方块（仍不越界）。
        let (cell_h, vg_eff) = if rows <= 0 {
            rows = 1;
            (grow.min(cell_ref).max(1), 0)
        } else {
            (cell_ref, vgap)
        };
        let pitch = cell_h + vg_eff;
        let mut prims = 0usize;
        // 第 `r` 行（0 = 贴着基线的那格）的方块屏幕矩形（四边通用）。
        let cell_rect = |pos: i32, along_off: i32, side: i32, r: i32| -> (i32, i32, i32, i32) {
            let d0 = r * pitch + (cell_h - side) / 2;
            let (lo, hi) = if grows_pos {
                (baseline + d0, baseline + d0 + side)
            } else {
                (baseline - d0 - side, baseline - d0)
            };
            if vertical {
                (lo, pos + along_off, hi - lo, side)
            } else {
                (pos + along_off, lo, side, hi - lo)
            }
        };
        for (b, &(pos, adv)) in slots.iter().enumerate() {
            let level = self.levels[b];
            let peak = self.peaks[b];
            // 低电平峰值同样不画满格（静息基线刻度已由 lit==0 && peak_lit==0 分支处理）。
            // `peaks` 在构造时已过一次 `sane_level`，这里不再重复净化。
            let peak_exact = peak * rows as f32;
            let peak_lit = if peak_exact < 0.5 {
                0
            } else {
                (peak_exact.ceil() as i32).clamp(0, rows) as usize
            };
            let col_w = (adv - gap).max(1).min(adv);
            let side = cell_h.min(col_w).max(1);
            let along_off = ((adv - side) / 2).max(0);
            // 低电平（level < 0.5/rows）不画满基线格；静息基线刻度 alpha 32（≤36），
            // 与发声亮柱拉开 ≥4 倍亮度差（UI_SPEC §3.3）。
            let exact = level * rows as f32;
            let low = exact < 0.5;
            let lit = if level > 0.0 && !low {
                exact.ceil().clamp(0.0, rows as f32) as usize
            } else {
                0
            };
            if lit == 0 && peak_lit == 0 {
                // 静息基线刻度：1px 细条，不画满一格。
                let tick_thick = 1;
                let (t0, t1) = if grows_pos {
                    (baseline, baseline + tick_thick)
                } else {
                    (baseline - tick_thick, baseline)
                };
                if vertical {
                    self.scene.push_rect(
                        t0,
                        pos + along_off,
                        (t1 - t0).max(1),
                        side,
                        self.base.with_alpha(PIXEL_BASELINE_TICK_ALPHA),
                    );
                } else {
                    self.scene.push_rect(
                        pos + along_off,
                        t0,
                        side,
                        (t1 - t0).max(1),
                        self.base.with_alpha(PIXEL_BASELINE_TICK_ALPHA),
                    );
                }
                prims += 1;
                continue;
            }
            for r in 0..lit {
                let alpha = pixel_cell_alpha(level, r, rows as usize, self.base_alpha);
                if alpha == 0 {
                    continue;
                }
                let (x, y, w, h) = cell_rect(pos, along_off, side, r as i32);
                self.scene.push_rect(x, y, w, h, self.base.with_alpha(alpha));
                prims += 1;
            }
            // 峰值余晖：从柱顶上一格到峰值格逐格变淡，最高一格为峰值帽（同基色，不换取色来源）。
            let trail = peak_lit.saturating_sub(lit);
            for d in 0..trail {
                let r = (lit + d) as i32;
                let frac = if trail <= 1 { 1.0 } else { (d + 1) as f32 / trail as f32 };
                let coef = if d + 1 == trail { 0.72 } else { 0.10 + 0.38 * frac };
                let alpha = (self.base_alpha as f32 * coef).round().clamp(0.0, 255.0) as u8;
                if alpha == 0 {
                    continue;
                }
                let (x, y, w, h) = cell_rect(pos, along_off, side, r);
                self.scene.push_rect(x, y, w, h, self.base.with_alpha(alpha));
                prims += 1;
            }
        }
        prims
    }

    /// 圆点矩阵：每个频带一列，沿生长轴排布**小圆点**，点亮数量 = `ceil(level × 总行数)`。
    ///
    /// 与像素柱刻意拉开观感：点径只有格宽约一半（`ceil(cell / 2)`，而不是像素柱的整块
    /// `cell × cell`），行距/列距不变，因此点与点之间留出明显空隙（默认 96dpi、14 带时
    /// 约 3px 的圆点 + 3~4px 的空隙，而不是 5px 方块几乎贴在一起）。每个点是真正的
    /// 圆（[`Self::push_dot`] 用中心三角扇，8~16 段按半径自适应），不走
    /// `push_round_rect`（半径 ≤1 会退化成方块；且四角圆角在 3~4px 尺寸下接近八边形）。
    fn draw_dots(&mut self) -> usize {
        let step = (self.total / self.count as i32).max(1);
        let gap = self.slot_gap(step);
        let grow = self.grow;
        let baseline = self.baseline();
        let vertical = self.vertical;
        let grows_pos = self.grows_positive();
        let slots = self.slots();
        // 全列统一的点阵网格：格高 = 最窄槽宽，保证所有列的圆点同尺寸、行对齐。
        let cell_ref = (step - gap).max(1);
        let vgap = gap.min(cell_ref.saturating_sub(1));
        let mut rows = (grow + vgap) / (cell_ref + vgap);
        let (cell, vg) = if rows <= 0 {
            rows = 1;
            (grow.min(cell_ref).max(1), 0)
        } else {
            (cell_ref, vgap)
        };
        let pitch = cell + vg;
        // 小圆点：直径约半个格宽（向上取整，至少 1px），保证与同样行/列网格上的
        // 像素方块一眼可分；半径保留 0.5px 精度，小圆点也能落在像素中心。
        let diameter = ((cell + 1) / 2).max(1).min(cell);
        let radius = (diameter as f32 / 2.0).min(cell as f32 / 2.0);
        let mut prims = 0usize;
        for (b, &(pos, adv)) in slots.iter().enumerate() {
            let level = self.levels[b];
            if level <= 0.0 {
                continue;
            }
            let lit = ((level * rows as f32).ceil() as i32).clamp(0, rows) as usize;
            if lit == 0 {
                continue;
            }
            let color = self.base.with_alpha(bar_alpha_with_base(level, self.base_alpha));
            let center_along = pos as f32 + adv as f32 / 2.0;
            for r in 0..lit {
                let rf = r as f32;
                let d = rf * pitch as f32 + cell as f32 / 2.0;
                let center_grow = if grows_pos {
                    baseline as f32 + d
                } else {
                    baseline as f32 - d
                };
                let (cx, cy) = if vertical {
                    (center_grow, center_along)
                } else {
                    (center_along, center_grow)
                };
                self.push_dot(cx, cy, radius, color);
                prims += 1;
            }
        }
        prims
    }

    /// 用中心三角扇画一个真正的小圆点（子像素坐标；段数随半径 8 / 12 / 16）。
    ///
    /// 不复用 `push_round_rect`：那里半径 ≤1 会退化成方块，小圆点在密集/小尺寸场景下
    /// 就会重新看起来像像素柱。圆点很小，8 段（半径 ≤1.5px）只需 24 个顶点。
    fn push_dot(&mut self, cx: f32, cy: f32, radius: f32, color: Rgba8) {
        if !cx.is_finite() || !cy.is_finite() || !radius.is_finite() || radius <= 0.0 || color.a == 0 {
            return;
        }
        let segments = if radius <= 1.5 {
            8
        } else if radius <= 3.0 {
            12
        } else {
            16
        };
        let step = std::f32::consts::TAU / segments as f32;
        let (mut ax, mut ay) = (cx + radius, cy);
        for i in 1..=segments {
            let a = step * i as f32;
            let (bx, by) = (cx + radius * a.cos(), cy + radius * a.sin());
            self.scene.push_triangle_f32((cx, cy), (ax, ay), (bx, by), color);
            ax = bx;
            ay = by;
        }
    }

    /// 波形：连续折线（描边，不填充）。电平先 3-tap 空间平滑，再 Catmull-Rom 逐像素
    /// 采样（与面积同一套曲线），每段用垂直于走向的细四边形（±厚度/2）连接成连续线。
    /// 线宽按 DPI 从 2 Epx 换算；线的中心线与 ±半宽全部夹在 rect 内。
    fn draw_wave(&mut self) -> usize {
        let total = self.total as usize;
        let mut src = self.levels.clone();
        meowody_audio::spatial_smooth_levels(&mut src);
        let levels = area_curve_levels(&src, total);
        let n = levels.len();
        if n < 2 {
            return 0;
        }
        let grow = self.grow;
        let th = px_from_epx(2, self.dpi).max(1).min(grow).min(self.total);
        if th <= 0 {
            return 0;
        }
        let thf = th as f32;
        let half = thf / 2.0;
        let grow_wave = grow as f32 - thf;
        let span = self.total as f32 - thf;
        if grow_wave <= 0.0 || span <= 0.0 {
            return 0;
        }
        let origin = self.axis_start() as f32;
        let baseline = self.baseline() as f32;
        let vertical = self.vertical;
        let grows_pos = self.grows_positive();
        let point = |i: usize, lv: f32| -> (f32, f32) {
            let along = origin + half + span * (i as f32 / (n - 1) as f32);
            // 距基线：从 half（0 电平，线贴基线）到 grow - half（满电平）。
            let d = half + lv.clamp(0.0, 1.0) * grow_wave;
            let c = if grows_pos { baseline + d } else { baseline - d };
            if vertical { (c, along) } else { (along, c) }
        };
        let mut prims = 0usize;
        let mut prev = point(0, levels[0]);
        for i in 0..n - 1 {
            let lv0 = levels[i];
            let lv1 = levels[i + 1];
            let a = prev;
            let b = point(i + 1, lv1);
            prev = b;
            if lv0 <= 0.0 && lv1 <= 0.0 {
                continue;
            }
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let len = (dx * dx + dy * dy).sqrt();
            if !len.is_finite() || len <= 1e-4 {
                continue;
            }
            let nx = -dy / len * half;
            let ny = dx / len * half;
            let color = self
                .base
                .with_alpha(bar_alpha_with_base((lv0 + lv1) * 0.5, self.base_alpha));
            let p0 = (a.0 + nx, a.1 + ny);
            let p1 = (b.0 + nx, b.1 + ny);
            let p2 = (b.0 - nx, b.1 - ny);
            let p3 = (a.0 - nx, a.1 - ny);
            self.scene.push_triangle_f32(p0, p1, p2, color);
            self.scene.push_triangle_f32(p0, p2, p3, color);
            prims += 1;
        }
        prims
    }

    /// 面积：连续填充 + crest 描边 + 抗锯齿羽化（旧 `draw_bars_area` 的逐行复刻）。
    ///
    /// 与旧实现的差异只有三处（均为批次 2 契约所需）：
    /// 1. 基色由 [`resolve_rgb`] 给出（旧实现固定 `accent_for(theme.dark)`；深色主题两者同为白）；
    /// 2. 生长轴跨度走 `grow`（高度百分比）；100% 时 `grow == 全长`，与旧版同参；
    /// 3. 两端电平都为 0 的段跳过（旧实现会发退化的零面积三角形；视觉与顶点几何不变，
    ///    只是静音时不再空转/不产生顶点）。
    fn draw_area(&mut self) -> usize {
        let total = self.total as usize;
        let mut src = self.levels.clone();
        meowody_audio::spatial_smooth_levels(&mut src);
        let levels = area_curve_levels(&src, total);
        if levels.len() < 2 {
            return 0;
        }
        let grow = self.grow;
        let grow_f = grow as f32;
        let base = self.base;
        let stroke = base.with_alpha(BAR_FULL_ALPHA);
        let base_alpha = self.base_alpha;
        let rect = self.rect;
        let vertical = self.vertical;
        let origin = if vertical { rect.y } else { rect.x };
        let baseline = self.baseline() as f32;
        let grows_pos = self.grows_positive();
        let gc = |d: f32| -> f32 { if grows_pos { baseline + d } else { baseline - d } };
        let mut prims = 0usize;
        for i in 0..levels.len() - 1 {
            let a = (origin + i as i32) as f32;
            let b = a + 1.0;
            let la = area_crest_len(levels[i], grow);
            let lb = area_crest_len(levels[i + 1], grow);
            if la <= 0.0 && lb <= 0.0 {
                continue;
            }
            let lv = (levels[i] + levels[i + 1]) * 0.5;
            let fill = base.with_alpha(bar_alpha_with_base(lv, base_alpha));
            let (base_a, base_b, crest_a, crest_b) = if vertical {
                ((baseline, a), (baseline, b), (gc(la), a), (gc(lb), b))
            } else {
                ((a, baseline), (b, baseline), (a, gc(la)), (b, gc(lb)))
            };
            self.scene.push_triangle_f32(base_a, base_b, crest_a, fill);
            self.scene.push_triangle_f32(crest_a, base_b, crest_b, fill);
            prims += 1;
            {
                // 描边：1px 厚、内侧亮线（两侧三角形拼成连续段，无缺口）。
                let (inner_a, inner_b) = if vertical {
                    ((gc((la - 1.0).max(0.0)), a), (gc((lb - 1.0).max(0.0)), b))
                } else {
                    ((a, gc((la - 1.0).max(0.0))), (b, gc((lb - 1.0).max(0.0))))
                };
                self.scene.push_triangle_f32(crest_a, crest_b, inner_b, stroke);
                self.scene.push_triangle_f32(crest_a, inner_b, inner_a, stroke);
                // 抗锯齿羽化带：crest 自由边外侧再铺 1px 渐变带（内侧满 alpha、外侧 0）。
                // 外沿 clamp 在 grow 内（四边通用，沿生长方向换算）。
                let (outer_a, outer_b) = if vertical {
                    ((gc((la + 1.0).min(grow_f)), a), (gc((lb + 1.0).min(grow_f)), b))
                } else {
                    ((a, gc((la + 1.0).min(grow_f))), (b, gc((lb + 1.0).min(grow_f))))
                };
                if outer_a != crest_a || outer_b != crest_b {
                    self.scene
                        .push_triangle_f32_alpha(crest_a, crest_b, outer_b, stroke, [1.0, 1.0, 0.0]);
                    self.scene
                        .push_triangle_f32_alpha(crest_a, outer_b, outer_a, stroke, [1.0, 0.0, 0.0]);
                }
            }
        }
        prims
    }
}

/// 面积/波形共用的 `levels` 插值：用 Catmull-Rom 把 `src` 的频带电平插值到
/// `out_count` 个采样点（旧 `session::area_curve_levels` 的逐行复刻）。
///
/// 非有限值按 0；输出夹到 0..=1。端点用 clamp 复制（与 AF `WriteTopCurve` / `WriteAreaOutline`
/// 的 `Math.Max(0, seg-1)` / `Math.Min(count-1, seg+2)` 同口径）。
fn area_curve_levels(src: &[f32], out_count: usize) -> Vec<f32> {
    let n = src.len();
    if n == 0 || out_count == 0 {
        return Vec::new();
    }
    let at = |i: usize| -> f32 {
        let v = src[i.min(n - 1)];
        if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 }
    };
    if n == 1 {
        return vec![at(0); out_count];
    }
    let mut out = Vec::with_capacity(out_count);
    for k in 0..out_count {
        let pos = if out_count == 1 {
            0.0
        } else {
            k as f32 * (n - 1) as f32 / (out_count - 1) as f32
        };
        let seg = (pos as usize).min(n - 2);
        let t = (pos - seg as f32).clamp(0.0, 1.0);
        let p0 = at(seg.saturating_sub(1));
        let p1 = at(seg);
        let p2 = at(seg + 1);
        let p3 = at((seg + 2).min(n - 1));
        let y = 0.5
            * (2.0 * p1
                + (-p0 + p2) * t
                + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t * t
                + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t * t * t);
        out.push(y.clamp(0.0, 1.0));
    }
    out
}

/// crest（自由边）在生长轴上离基线的像素距离（子像素精度；旧 `area_crest_len` 逐行复刻）。
///
/// 返回 f32 而非整数：Catmull-Rom 是连续量，保留小数交给 `push_triangle_f32` 画连续曲线。
fn area_crest_len(level: f32, grow: i32) -> f32 {
    if grow <= 0 || !level.is_finite() || level <= 0.0 {
        return 0.0;
    }
    ((grow as f32) * level).clamp(0.0, grow as f32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use meowody_core::Rect;

    const H_RECT: Rect = Rect::from_xywh(20, 10, 96, 48);
    /// 六种主频谱样式（v11 起底边声波是独立叠加层，不再占用样式枚举）。
    const LEGACY_SIX: [SpectrumStyle; 6] = [
        SpectrumStyle::Bars,
        SpectrumStyle::Wave,
        SpectrumStyle::Pixels,
        SpectrumStyle::Mirror,
        SpectrumStyle::Dots,
        SpectrumStyle::Area,
    ];

    const V_RECT: Rect = Rect::from_xywh(10, 20, 48, 96);

    fn cfg(style: SpectrumStyle, height: u8, source: SpectrumColorSource) -> SpectrumConfig {
        SpectrumConfig {
            style,
            height_percent: height,
            color_source: source,
            ..SpectrumConfig::default()
        }
    }

    fn paint<'a>(
        rect: Rect,
        bars: &'a Bars,
        config: SpectrumConfig,
        theme: Theme,
        cover: Option<[u8; 3]>,
        dpi: u32,
        tier: MotionTier,
    ) -> SpectrumPaint<'a> {
        SpectrumPaint {
            rect,
            bars,
            config,
            theme,
            cover_accent: cover,
            foreground_rgb: None,
            dpi,
            tier,
            edge: if rect.h >= rect.w {
                TaskbarEdge::Left
            } else {
                TaskbarEdge::Bottom
            },
        }
    }

    /// 简单构造：前 `levels.len()` 个频带按给定电平，峰值默认同电平。
    fn bars_with(levels: &[f32]) -> Bars {
        let mut b = Bars {
            count: levels.len() as u32,
            ..Bars::default()
        };
        for (i, &v) in levels.iter().enumerate() {
            b.levels[i] = v;
            b.peaks[i] = v;
        }
        b
    }

    fn bars_with_peaks(levels: &[f32], peaks: &[f32]) -> Bars {
        let mut b = bars_with(levels);
        for (i, &v) in peaks.iter().enumerate() {
            b.peaks[i] = v;
        }
        b
    }

    fn bars_all(level: f32) -> Bars {
        bars_with(&[level; 14])
    }

    fn bars_mixed() -> Bars {
        let levels = [0.2, 0.5, 0.8, 1.0, 0.6, 0.3, 0.9, 0.45, 0.7, 0.1, 0.55, 0.33, 0.95, 0.4];
        let peaks = [0.3, 0.7, 0.8, 1.0, 0.85, 0.4, 0.9, 0.6, 0.7, 0.25, 0.55, 0.4, 0.95, 0.5];
        bars_with_peaks(&levels, &peaks)
    }

    fn to_px(scene: &Scene, ndc: [f32; 2]) -> (f32, f32) {
        (
            (ndc[0] + 1.0) * 0.5 * scene.width as f32,
            (1.0 - ndc[1]) * 0.5 * scene.height as f32,
        )
    }

    /// 断言：全部顶点有限、在 rect 内、颜色合法（预乘：rgb ≤ a）。
    fn assert_sane(scene: &Scene, rect: Rect, label: &str) {
        let eps = 0.02f32;
        for (i, v) in scene.vertices.iter().enumerate() {
            assert!(
                v.ndc[0].is_finite() && v.ndc[1].is_finite(),
                "{label}: 第 {i} 个顶点 NDC 非有限 {:?}",
                v.ndc
            );
            for (c, ch) in v.color.iter().enumerate() {
                assert!(
                    ch.is_finite() && (0.0..=1.0).contains(ch),
                    "{label}: 第 {i} 个顶点颜色分量 {c}={ch} 非法"
                );
            }
            assert!(
                v.color[0] <= v.color[3] + 1e-4 && v.color[1] <= v.color[3] + 1e-4 && v.color[2] <= v.color[3] + 1e-4,
                "{label}: 第 {i} 个顶点不是合法预乘色 {:?}",
                v.color
            );
            let (x, y) = to_px(scene, v.ndc);
            assert!(
                x >= rect.x as f32 - eps
                    && x <= (rect.x + rect.w) as f32 + eps
                    && y >= rect.y as f32 - eps
                    && y <= (rect.y + rect.h) as f32 + eps,
                "{label}: 第 {i} 个顶点 ({x:.3}, {y:.3}) 越出 rect {rect:?}"
            );
        }
    }

    /// 像素中心采样：把 `Scene` 的所有三角形覆盖到 `rect` 上，返回逐像素的覆盖位图
    /// （行优先）。用于验证用户**实际看到的轮廓**不同，而不只是顶点数/原语数不同。
    fn coverage_mask(scene: &Scene, rect: Rect) -> Vec<bool> {
        let rw = rect.w.max(0) as usize;
        let rh = rect.h.max(0) as usize;
        let mut mask = vec![false; rw * rh];
        for tri in scene.vertices.as_chunks::<3>().0 {
            let a = to_px(scene, tri[0].ndc);
            let b = to_px(scene, tri[1].ndc);
            let c = to_px(scene, tri[2].ndc);
            let min_x = a.0.min(b.0).min(c.0).floor().max(rect.x as f32) as i32;
            let max_x = a.0.max(b.0).max(c.0).ceil().min((rect.x + rect.w) as f32) as i32;
            let min_y = a.1.min(b.1).min(c.1).floor().max(rect.y as f32) as i32;
            let max_y = a.1.max(b.1).max(c.1).ceil().min((rect.y + rect.h) as f32) as i32;
            let area = (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0);
            if area.abs() < 1e-6 {
                continue;
            }
            for y in min_y..max_y {
                for x in min_x..max_x {
                    let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                    let cross =
                        |p: (f32, f32), q: (f32, f32)| -> f32 { (q.0 - p.0) * (py - p.1) - (q.1 - p.1) * (px - p.0) };
                    let (d0, d1, d2) = (cross(a, b), cross(b, c), cross(c, a));
                    if (d0 >= 0.0 && d1 >= 0.0 && d2 >= 0.0) || (d0 <= 0.0 && d1 <= 0.0 && d2 <= 0.0) {
                        let idx = (y - rect.y) as usize * rw + (x - rect.x) as usize;
                        mask[idx] = true;
                    }
                }
            }
        }
        mask
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(
        rect: Rect,
        bars: &Bars,
        style: SpectrumStyle,
        height: u8,
        source: SpectrumColorSource,
        theme: Theme,
        cover: Option<[u8; 3]>,
        dpi: u32,
        tier: MotionTier,
    ) -> (Scene, SpectrumDrawStats) {
        let mut scene = Scene::new(480, 320);
        let stats = draw_spectrum(
            &mut scene,
            &paint(rect, bars, cfg(style, height, source), theme, cover, dpi, tier),
        );
        (scene, stats)
    }

    /// 1) 六种样式对非零柱：横竖两向都有非空几何；stats 与 Scene 一致。
    #[test]
    fn six_styles_draw_non_empty_geometry_in_both_orientations() {
        let bars = bars_mixed();
        for style in LEGACY_SIX {
            for (rect, vertical) in [(H_RECT, false), (V_RECT, true)] {
                let (scene, stats) = draw(
                    rect,
                    &bars,
                    style,
                    100,
                    SpectrumColorSource::Foreground,
                    Theme::DARK,
                    None,
                    96,
                    MotionTier::Full,
                );
                let label = format!("{style:?}/vertical={vertical}");
                assert!(!scene.vertices.is_empty(), "{label}: 应画出顶点");
                assert!(stats.vertices > 0, "{label}: stats.vertices 应 > 0");
                assert!(stats.primitives > 0, "{label}: stats.primitives 应 > 0");
                assert_eq!(
                    stats.vertices,
                    scene.vertices.len(),
                    "{label}: stats 顶点数与 Scene 不一致"
                );
                assert_eq!(stats.growth_px, 48, "{label}: 满高度生长轴跨度应为短边 48");
                assert_eq!(stats.color, [255, 255, 255], "{label}: 深色主题前景色应为白");
                assert!(stats.max_extent_px > 0, "{label}: 最大伸展应 > 0");
                assert_sane(&scene, rect, &label);
            }
        }
    }

    /// 2) 六种样式必须真的不同：在 H_RECT 上以像素中心采样各自轮廓，两两覆盖位图不同；
    ///    圆点还必须是“小圆点”（覆盖明显小于像素方块、由小圆三角扇构成），
    ///    防止回到“84% 格宽的大圆角块 ≈ 像素柱”的换皮实现。
    #[test]
    fn six_styles_are_pairwise_distinct() {
        // 批次 5：像素柱新增峰值余晖后会多出若干行方块；这里要比较的是「同一批电平」下
        // 圆点与方块的数量/尺寸，故用峰值=电平的输入（余晖另有专项测试）。
        let bars = bars_with(&[0.2, 0.5, 0.8, 1.0, 0.6, 0.3, 0.9, 0.45, 0.7, 0.1, 0.55, 0.33, 0.95, 0.4]);
        let mut painted = Vec::new();
        for style in LEGACY_SIX {
            let (scene, stats) = draw(
                H_RECT,
                &bars,
                style,
                100,
                SpectrumColorSource::Foreground,
                Theme::DARK,
                None,
                96,
                MotionTier::Full,
            );
            let mask = coverage_mask(&scene, H_RECT);
            let covered = mask.iter().filter(|&&v| v).count();
            assert!(covered > 0, "{style:?}: 非零输入应有可见覆盖");
            painted.push((style, mask, covered, scene.vertices.len(), stats));
        }
        let area = (H_RECT.w * H_RECT.h) as usize;
        for i in 0..painted.len() {
            for j in (i + 1)..painted.len() {
                let diff = painted[i]
                    .1
                    .iter()
                    .zip(painted[j].1.iter())
                    .filter(|(a, b)| a != b)
                    .count();
                assert!(
                    diff * 100 >= area,
                    "{:?} 与 {:?} 可见轮廓过于相似：仅 {diff}/{area} 像素不同",
                    painted[i].0,
                    painted[j].0
                );
            }
        }
        let dots = painted.iter().find(|p| p.0 == SpectrumStyle::Dots).unwrap();
        let pixels = painted.iter().find(|p| p.0 == SpectrumStyle::Pixels).unwrap();
        assert_eq!(
            dots.4.primitives, pixels.4.primitives,
            "同一批电平下点/方块数量相同才能比较尺寸"
        );
        assert_eq!(
            dots.4.vertices,
            dots.4.primitives * 24,
            "默认 96dpi 下每个小圆点应为 8 段中心扇（24 顶点）"
        );
        assert!(
            dots.2 * 100 < pixels.2 * 35,
            "圆点覆盖应明显小于像素方块（<35%）：dots={} px, pixels={} px",
            dots.2,
            pixels.2
        );
        let diff = dots.1.iter().zip(pixels.1.iter()).filter(|(a, b)| a != b).count();
        assert!(
            diff * 100 >= area * 20,
            "圆点与像素柱应有大片不同轮廓：仅 {diff}/{area} 像素不同（dots={}px, pixels={}px）",
            dots.2,
            pixels.2
        );
    }

    /// 批次 5：像素柱峰值余晖 —— 同一批电平，带更高 `peaks` 时像素柱多出柱顶以上的余晖方块；
    /// 其余五种旧样式完全不受 `peaks` 影响。
    #[test]
    fn pixels_peak_afterglow_adds_trail_above_bar_only_for_pixels() {
        let levels = [0.2, 0.5, 0.8, 1.0, 0.6, 0.3, 0.9, 0.45, 0.7, 0.1, 0.55, 0.33, 0.95, 0.4];
        let peaks = [0.3, 0.7, 0.8, 1.0, 0.85, 0.4, 0.9, 0.6, 0.7, 0.25, 0.55, 0.4, 0.95, 0.5];
        let flat = bars_with(&levels);
        let high = bars_with_peaks(&levels, &peaks);
        for style in LEGACY_SIX {
            let (s_flat, st_flat) = draw(
                H_RECT,
                &flat,
                style,
                100,
                SpectrumColorSource::Foreground,
                Theme::DARK,
                None,
                96,
                MotionTier::Full,
            );
            let (s_high, st_high) = draw(
                H_RECT,
                &high,
                style,
                100,
                SpectrumColorSource::Foreground,
                Theme::DARK,
                None,
                96,
                MotionTier::Full,
            );
            assert_sane(&s_flat, H_RECT, &format!("{style:?}/flat"));
            assert_sane(&s_high, H_RECT, &format!("{style:?}/high"));
            if style == SpectrumStyle::Pixels {
                assert!(
                    st_high.primitives > st_flat.primitives,
                    "像素柱带高峰值应有额外余晖方块: flat={} high={}",
                    st_flat.primitives,
                    st_high.primitives
                );
                assert!(st_high.vertices > st_flat.vertices);
                let mask_flat = coverage_mask(&s_flat, H_RECT);
                let mask_high = coverage_mask(&s_high, H_RECT);
                assert!(
                    mask_high.iter().zip(mask_flat.iter()).any(|(a, b)| *a && !*b),
                    "余晖应落在柱顶以上（原先没有方块的位置）"
                );
            } else {
                assert_eq!(s_high.vertices, s_flat.vertices, "{style:?}: 峰值不得影响非像素样式");
                assert_eq!(st_high.primitives, st_flat.primitives, "{style:?}");
            }
        }
    }

    /// 批次 5：余晖用同一基色（不改取色来源），且电平归零后峰值保持/回落期间余晖仍在。
    #[test]
    fn pixels_peak_afterglow_keeps_color_and_survives_zero_level() {
        let spikes = bars_with_peaks(&[0.0; 14], &[0.9; 14]);
        let (scene, stats) = draw(
            H_RECT,
            &spikes,
            SpectrumStyle::Pixels,
            100,
            SpectrumColorSource::Cover,
            Theme::DARK,
            Some([200, 80, 40]),
            96,
            MotionTier::Full,
        );
        assert!(stats.vertices > 0, "电平归零但峰值仍高时像素柱仍应画余晖");
        assert_sane(&scene, H_RECT, "pixels/spikes-only");
        for v in &scene.vertices {
            assert!(v.color[3] > 0.0);
            let r = v.color[0] / v.color[3];
            let g = v.color[1] / v.color[3];
            let b = v.color[2] / v.color[3];
            assert!(
                (r - 200.0 / 255.0).abs() < 0.02 && (g - 80.0 / 255.0).abs() < 0.02 && (b - 40.0 / 255.0).abs() < 0.02,
                "余晖必须沿用取色来源（封面主色），实际 ({r:.3},{g:.3},{b:.3})"
            );
        }
        // 余晖的峰值帽格应比更低一格更亮（逐格淡出、最高一格最亮）。
        let levels = [0.1; 14];
        let with_peak = bars_with_peaks(&levels, &[1.0; 14]);
        let (s, _) = draw(
            H_RECT,
            &with_peak,
            SpectrumStyle::Pixels,
            100,
            SpectrumColorSource::Foreground,
            Theme::DARK,
            None,
            96,
            MotionTier::Full,
        );
        let mut alphas: Vec<f32> = s.vertices.iter().map(|v| v.color[3]).collect();
        alphas.sort_by(|a, b| a.partial_cmp(b).unwrap());
        alphas.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
        assert!(alphas.len() >= 3, "柱体 + 余晖渐变应至少有 3 档不透明度: {alphas:?}");
    }

    /// 3) 静音 / 空 bars / 全 NaN：所有样式横竖两向都不画（无脚，也无空顶点）。
    #[test]
    fn silent_empty_and_nan_bars_draw_nothing() {
        let silent = Bars::silent(14);
        let mut empty = Bars::silent(14);
        empty.count = 0;
        let nan = bars_with(&[f32::NAN; 14]);
        for style in SpectrumStyle::ALL {
            for (rect, vertical) in [(H_RECT, false), (V_RECT, true)] {
                for (name, bars) in [("silent", &silent), ("empty", &empty), ("nan", &nan)] {
                    let (scene, stats) = draw(
                        rect,
                        bars,
                        style,
                        100,
                        SpectrumColorSource::Foreground,
                        Theme::DARK,
                        None,
                        96,
                        MotionTier::Full,
                    );
                    let label = format!("{style:?}/{name}/vertical={vertical}");
                    // v2.1 §3.3：Pixels 在静息/低电平画 1px 基线刻度（alpha ≤36），
                    // 其余五样式静音仍应无任何顶点；空输入（count=0）一律无顶点。
                    let pixels_tick = style == SpectrumStyle::Pixels && name != "empty";
                    if pixels_tick {
                        assert!(!scene.vertices.is_empty(), "{label}: 静息像素柱应画基线刻度");
                        for v in &scene.vertices {
                            let a = (v.color[3] * 255.0).round().clamp(0.0, 255.0) as u8;
                            assert!(a <= 36, "{label}: 静息基线刻度 alpha 必须 ≤36，实得 {a}");
                        }
                        assert_eq!(stats.primitives, 14, "{label}: 14 列各一个刻度");
                        assert_eq!(stats.growth_px, 48, "{label}");
                        assert_eq!(stats.color, [255, 255, 255], "{label}");
                        continue;
                    }
                    assert!(
                        scene.vertices.is_empty(),
                        "{label}: 静音应无顶点，实得 {}",
                        scene.vertices.len()
                    );
                    assert_eq!(stats.vertices, 0, "{label}");
                    assert_eq!(stats.primitives, 0, "{label}");
                    assert_eq!(stats.max_extent_px, 0, "{label}");
                    assert_eq!(stats.growth_px, 48, "{label}: 空输入也该报告可用跨度");
                    assert_eq!(stats.color, [255, 255, 255], "{label}");
                }
            }
        }
    }

    /// 4) 非有限 / 越界电平被卫生处理：NaN→0、+INF/2.0→1、−INF/−1→0；
    ///    所有样式横竖两向无 panic、顶点有限、预乘色合法、都在 rect 内。
    #[test]
    fn non_finite_and_out_of_range_levels_are_sanitized() {
        let levels = [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            2.0,
            -1.0,
            0.5,
            f32::NAN,
            1.0,
            f32::INFINITY,
            0.0,
            -0.0,
            0.25,
            3.5,
            f32::NAN,
        ];
        let peaks = [
            f32::INFINITY,
            f32::NAN,
            1.0,
            f32::INFINITY,
            0.0,
            f32::NAN,
            0.75,
            f32::INFINITY,
            f32::NAN,
            0.3,
            0.0,
            1.5,
            f32::NAN,
            -2.0,
        ];
        let bars = bars_with_peaks(&levels, &peaks);
        for style in LEGACY_SIX {
            for (rect, vertical) in [(H_RECT, false), (V_RECT, true)] {
                for tier in [MotionTier::Full, MotionTier::Reduced, MotionTier::Instant] {
                    let (scene, stats) = draw(
                        rect,
                        &bars,
                        style,
                        100,
                        SpectrumColorSource::Foreground,
                        Theme::DARK,
                        None,
                        96,
                        tier,
                    );
                    let label = format!("{style:?}/vertical={vertical}/tier={tier:?}");
                    assert!(stats.vertices > 0, "{label}: 含 +INF/2.0 的输入应画出东西");
                    assert_sane(&scene, rect, &label);
                }
            }
        }
    }

    /// 5) 高度百分比：100 / 50 / 30 的生长轴跨度与「实际最大伸展」逐级严格递减；
    ///    越界百分比夹到 30 与 100。
    #[test]
    fn height_percent_scales_extent_monotonically() {
        let bars = bars_all(1.0);
        for style in LEGACY_SIX {
            for (rect, vertical) in [(H_RECT, false), (V_RECT, true)] {
                let mut extents = Vec::new();
                let mut growths = Vec::new();
                for pct in [100u8, 50, 30] {
                    let (scene, stats) = draw(
                        rect,
                        &bars,
                        style,
                        pct,
                        SpectrumColorSource::Foreground,
                        Theme::DARK,
                        None,
                        96,
                        MotionTier::Full,
                    );
                    let label = format!("{style:?}/pct={pct}/vertical={vertical}");
                    assert!(stats.vertices > 0, "{label}: 应画出顶点");
                    assert_sane(&scene, rect, &label);
                    extents.push(stats.max_extent_px);
                    growths.push(stats.growth_px);
                }
                assert_eq!(growths, vec![48, 24, 14], "{style:?}/vertical={vertical}: 生长轴跨度");
                assert!(
                    extents[0] > extents[1] && extents[1] > extents[2],
                    "{style:?}/vertical={vertical}: 100/50/30 最大伸展应严格递减，实得 {extents:?}"
                );
                assert!(
                    extents[0] <= 48 && extents[2] <= 14,
                    "{style:?}/vertical={vertical}: 伸展不得超出缩放后的跨度 {extents:?}"
                );
                // 越界百分比：0 夹到 30、255 夹到 100。
                let (_, low) = draw(
                    rect,
                    &bars,
                    style,
                    0,
                    SpectrumColorSource::Foreground,
                    Theme::DARK,
                    None,
                    96,
                    MotionTier::Full,
                );
                let (_, high) = draw(
                    rect,
                    &bars,
                    style,
                    255,
                    SpectrumColorSource::Foreground,
                    Theme::DARK,
                    None,
                    96,
                    MotionTier::Full,
                );
                assert_eq!(low.growth_px, 14, "{style:?}: 0% 应夹到 30%");
                assert_eq!(low.max_extent_px, extents[2], "{style:?}: 0% 应与 30% 等价");
                assert_eq!(high.growth_px, 48, "{style:?}: 255% 应夹到 100%");
                assert_eq!(high.max_extent_px, extents[0], "{style:?}: 255% 应与 100% 等价");
            }
        }
    }

    /// 6) 竖/横方向生长正确：
    ///    - 非镜像样式在 0.5 电平下只占基线一侧（横排：全部顶点 y ≥ rect.y + rect.h/4；
    ///      竖排：全部顶点 x ≤ rect.x + rect.w*3/4），且满电平的伸展 > 半电平；
    ///    - 镜像样式关于生长轴中线严格对称；
    ///    - 频带沿长边从起点端排布：只有第 0 带响时，几何只出现在长边的前半段。
    #[test]
    fn growth_direction_symmetry_and_band_order() {
        let half = bars_all(0.5);
        let full = bars_all(1.0);
        for style in LEGACY_SIX {
            for (rect, vertical) in [(H_RECT, false), (V_RECT, true)] {
                let label = format!("{style:?}/vertical={vertical}");
                let (scene, _) = draw(
                    rect,
                    &half,
                    style,
                    100,
                    SpectrumColorSource::Foreground,
                    Theme::DARK,
                    None,
                    96,
                    MotionTier::Full,
                );
                assert!(!scene.vertices.is_empty(), "{label}: 0.5 电平应画出顶点");
                assert_sane(&scene, rect, &label);
                let pts: Vec<(f32, f32)> = scene.vertices.iter().map(|v| to_px(&scene, v.ndc)).collect();
                if style == SpectrumStyle::Mirror {
                    if vertical {
                        let center = rect.x as f32 + rect.w as f32 / 2.0;
                        let min = pts.iter().map(|p| p.0).fold(f32::INFINITY, f32::min);
                        let max = pts.iter().map(|p| p.0).fold(f32::NEG_INFINITY, f32::max);
                        assert!(
                            (min + max - 2.0 * center).abs() < 0.05,
                            "{label}: 竖排镜像应关于 x={center} 对称，得 [{min},{max}]"
                        );
                    } else {
                        let center = rect.y as f32 + rect.h as f32 / 2.0;
                        let min = pts.iter().map(|p| p.1).fold(f32::INFINITY, f32::min);
                        let max = pts.iter().map(|p| p.1).fold(f32::NEG_INFINITY, f32::max);
                        assert!(
                            (min + max - 2.0 * center).abs() < 0.05,
                            "{label}: 横排镜像应关于 y={center} 对称，得 [{min},{max}]"
                        );
                    }
                } else if vertical {
                    let limit = rect.x as f32 + rect.w as f32 * 0.75;
                    assert!(
                        pts.iter().all(|p| p.0 <= limit + 0.02),
                        "{label}: 竖排 0.5 电平应只在左侧 3/4 内（向右生长），limit={limit}"
                    );
                } else {
                    let limit = rect.y as f32 + rect.h as f32 * 0.25;
                    assert!(
                        pts.iter().all(|p| p.1 >= limit - 0.02),
                        "{label}: 横排 0.5 电平应只在下方 3/4 内（向上生长），limit={limit}"
                    );
                }
                // 满电平伸展 > 半电平伸展。
                let (_, s_half) = draw(
                    rect,
                    &half,
                    style,
                    100,
                    SpectrumColorSource::Foreground,
                    Theme::DARK,
                    None,
                    96,
                    MotionTier::Full,
                );
                let (_, s_full) = draw(
                    rect,
                    &full,
                    style,
                    100,
                    SpectrumColorSource::Foreground,
                    Theme::DARK,
                    None,
                    96,
                    MotionTier::Full,
                );
                assert!(
                    s_full.max_extent_px > s_half.max_extent_px,
                    "{label}: 满电平伸展 {} 应大于半电平 {}",
                    s_full.max_extent_px,
                    s_half.max_extent_px
                );

                // 只有第 0 带响：几何只出现在长边前半段（频带沿长边从起点端排布）。
                let mut first = [0.0f32; 14];
                first[0] = 1.0;
                let bars_first = bars_with(&first);
                let (scene, stats) = draw(
                    rect,
                    &bars_first,
                    style,
                    100,
                    SpectrumColorSource::Foreground,
                    Theme::DARK,
                    None,
                    96,
                    MotionTier::Full,
                );
                assert!(stats.vertices > 0, "{label}: 第 0 带响应画出顶点");
                assert_sane(&scene, rect, &label);
                for v in &scene.vertices {
                    // v2.1：Pixels 的静息基线刻度（alpha ≤36）允许出现在所有列；只检查发声亮格。
                    if style == SpectrumStyle::Pixels && v.color[3] <= 36.5 / 255.0 {
                        continue;
                    }
                    let (x, y) = to_px(&scene, v.ndc);
                    if vertical {
                        assert!(
                            y <= rect.y as f32 + rect.h as f32 * 0.5 + 0.02,
                            "{label}: 竖排第 0 带应只在上半段，得 y={y}"
                        );
                    } else {
                        assert!(
                            x <= rect.x as f32 + rect.w as f32 * 0.5 + 0.02,
                            "{label}: 横排第 0 带应只在左半段，得 x={x}"
                        );
                    }
                }
            }
        }
    }

    /// 7) 取色：前景 / 封面 / 无效封面回落；前景来源忽略封面；实际顶点色相跟随解析结果。
    #[test]
    fn colors_follow_foreground_or_cover_with_fallback() {
        let dark_fg = resolve_color(&Theme::DARK, None, SpectrumColorSource::Foreground);
        let light_fg = resolve_color(&Theme::LIGHT, None, SpectrumColorSource::Foreground);
        // 纯色种子（不透明）
        assert_eq!((dark_fg.r, dark_fg.g, dark_fg.b, dark_fg.a), (255, 255, 255, 255));
        assert_eq!((light_fg.r, light_fg.g, light_fg.b, light_fg.a), (0, 0, 0, 255));
        // 前景来源忽略封面主色
        assert_eq!(
            resolve_color(&Theme::DARK, Some([12, 134, 210]), SpectrumColorSource::Foreground),
            dark_fg
        );
        assert_eq!(
            resolve_color(&Theme::LIGHT, Some([12, 134, 210]), SpectrumColorSource::Foreground),
            light_fg
        );
        // 封面来源：有效主色直取
        let cover = resolve_color(&Theme::DARK, Some([12, 134, 210]), SpectrumColorSource::Cover);
        assert_eq!((cover.r, cover.g, cover.b, cover.a), (12, 134, 210, 255));
        assert_eq!(
            resolve_rgb(&Theme::LIGHT, Some([12, 134, 210]), SpectrumColorSource::Cover),
            [12, 134, 210]
        );
        // 无封面 / 全黑哨兵 → 回落前景
        for bad in [None, Some([0, 0, 0])] {
            assert_eq!(
                resolve_color(&Theme::DARK, bad, SpectrumColorSource::Cover),
                dark_fg,
                "深色主题 {bad:?} 应回落前景"
            );
            assert_eq!(
                resolve_color(&Theme::LIGHT, bad, SpectrumColorSource::Cover),
                light_fg,
                "浅色主题 {bad:?} 应回落前景"
            );
        }
        assert!(!is_usable_cover_accent([0, 0, 0]));
        assert!(is_usable_cover_accent([1, 0, 0]));
        assert!(is_usable_cover_accent([255, 255, 255]));

        // 实际绘制：封面主色 → stats.color 与每个非透明顶点的色相都是 [200, 80, 40]。
        let bars = bars_mixed();
        let accent = [200u8, 80, 40];
        for style in LEGACY_SIX {
            let (scene, stats) = draw(
                H_RECT,
                &bars,
                style,
                100,
                SpectrumColorSource::Cover,
                Theme::DARK,
                Some(accent),
                96,
                MotionTier::Full,
            );
            assert_eq!(stats.color, accent, "{style:?}: stats.color 应为封面主色");
            let mut opaque = 0usize;
            for v in &scene.vertices {
                if v.color[3] <= 0.01 {
                    continue;
                }
                opaque += 1;
                let ratio_r = v.color[0] / v.color[3];
                let ratio_g = v.color[1] / v.color[3];
                let ratio_b = v.color[2] / v.color[3];
                assert!(
                    (ratio_r - 200.0 / 255.0).abs() < 0.01
                        && (ratio_g - 80.0 / 255.0).abs() < 0.01
                        && (ratio_b - 40.0 / 255.0).abs() < 0.01,
                    "{style:?}: 顶点色相 ({ratio_r:.3},{ratio_g:.3},{ratio_b:.3}) 应等于封面主色 [200,80,40]"
                );
            }
            assert!(opaque > 0, "{style:?}: 应有非透明顶点");
        }

        // 封面来源但无效/没有封面 → 顶点色相与前景色一致（深色 = 白）。
        for bad in [None, Some([0, 0, 0])] {
            let (scene, stats) = draw(
                H_RECT,
                &bars,
                SpectrumStyle::Bars,
                100,
                SpectrumColorSource::Cover,
                Theme::DARK,
                bad,
                96,
                MotionTier::Full,
            );
            assert_eq!(stats.color, [255, 255, 255], "无效封面 {bad:?} 应回落白色前景");
            for v in &scene.vertices {
                if v.color[3] > 0.01 {
                    assert!((v.color[0] - v.color[3]).abs() < 0.01, "回落前景后应为白色系");
                    assert!((v.color[1] - v.color[3]).abs() < 0.01, "回落前景后应为白色系");
                    assert!((v.color[2] - v.color[3]).abs() < 0.01, "回落前景后应为白色系");
                }
            }
        }

        // 浅色主题前景 = 黑（RGB 0,0,0），绘制时用 alpha 表达，RGB 仍为 0。
        let (scene, stats) = draw(
            H_RECT,
            &bars,
            SpectrumStyle::Area,
            100,
            SpectrumColorSource::Foreground,
            Theme::LIGHT,
            Some([12, 134, 210]),
            96,
            MotionTier::Full,
        );
        assert_eq!(stats.color, [0, 0, 0]);
        assert!(!scene.vertices.is_empty());
        assert!(
            scene
                .vertices
                .iter()
                .all(|v| v.color[0] == 0.0 && v.color[1] == 0.0 && v.color[2] == 0.0),
            "浅色主题前景应为纯黑 RGB"
        );
    }

    /// 8) 样式切换无状态：不改输入、确定性、与上一帧画过的样式无关；
    ///    同一 Scene clear 后再画结果逐顶点一致。
    #[test]
    fn style_switching_is_stateless_and_input_is_never_cleared() {
        let bars = bars_mixed();
        let snapshot = bars;
        let styles = SpectrumStyle::ALL;

        // 每种样式独立画一次，作为基准。
        let baseline: Vec<Scene> = styles
            .iter()
            .map(|&st| {
                draw(
                    H_RECT,
                    &bars,
                    st,
                    100,
                    SpectrumColorSource::Foreground,
                    Theme::DARK,
                    None,
                    96,
                    MotionTier::Full,
                )
                .0
            })
            .collect();
        assert_eq!(bars, snapshot, "绘制不得修改输入 Bars");

        // 模拟逐帧切换：A → B → C → … 每次都在复用且已 clear 的 Scene 上画。
        let mut scene = Scene::new(480, 320);
        for round in 0..2 {
            for (i, &st) in styles.iter().enumerate() {
                scene.clear();
                let stats = draw_spectrum(
                    &mut scene,
                    &paint(
                        H_RECT,
                        &bars,
                        cfg(st, 100, SpectrumColorSource::Foreground),
                        Theme::DARK,
                        None,
                        96,
                        MotionTier::Full,
                    ),
                );
                assert_eq!(
                    scene, baseline[i],
                    "第 {round} 轮切到 {st:?}: 输出应与独立绘制逐顶点一致（无跨帧残留/状态）"
                );
                assert_eq!(stats.vertices, baseline[i].vertices.len());
                assert_eq!(bars, snapshot, "切换 {st:?} 后输入 Bars 被改动");
                assert!(bars.levels.iter().any(|&v| v > 0.0), "输入不得被清零");
                assert!(bars.peaks.iter().any(|&v| v > 0.0), "峰值不得被清零");
            }
        }

        // 反向顺序再切一轮，结果仍与基准一致。
        for (i, &st) in styles.iter().enumerate().rev() {
            scene.clear();
            draw_spectrum(
                &mut scene,
                &paint(
                    H_RECT,
                    &bars,
                    cfg(st, 100, SpectrumColorSource::Foreground),
                    Theme::DARK,
                    None,
                    96,
                    MotionTier::Full,
                ),
            );
            assert_eq!(scene, baseline[i], "反向切到 {st:?} 应与独立绘制一致");
        }

        // 相同输入两次绘制输出逐位一致（确定性）。
        let (a, sa) = draw(
            H_RECT,
            &bars,
            SpectrumStyle::Dots,
            70,
            SpectrumColorSource::Cover,
            Theme::DARK,
            Some([90, 180, 60]),
            144,
            MotionTier::Full,
        );
        let (b, sb) = draw(
            H_RECT,
            &bars,
            SpectrumStyle::Dots,
            70,
            SpectrumColorSource::Cover,
            Theme::DARK,
            Some([90, 180, 60]),
            144,
            MotionTier::Full,
        );
        assert_eq!(a, b);
        assert_eq!(sa, sb);
    }

    /// 9) 面积默认观感复刻旧实现：
    ///    - 竖排 48×96、满电平、14 带、100%：95 段 × 12 顶点 = 1140（旧 session 测试同值）；
    ///    - 排列轴翻倍（48×192）：191 段 → 2292，近线性增长；
    ///    - 部分电平有零 alpha 的羽化外沿顶点，且坐标保留子像素小数。
    #[test]
    fn area_matches_legacy_geometry_at_default() {
        let full = bars_all(1.0);
        for (h, want) in [(96i32, 1140usize), (192, 2292)] {
            let rect = Rect::from_xywh(0, 0, 48, h);
            let (scene, stats) = draw(
                rect,
                &full,
                SpectrumStyle::Area,
                100,
                SpectrumColorSource::Foreground,
                Theme::DARK,
                None,
                96,
                MotionTier::Full,
            );
            assert_eq!(
                stats.vertices,
                want,
                "满电平面积（48×{h}）应复刻旧 draw_bars_area：每段 12 顶点，共 {} 段",
                h - 1
            );
            assert_eq!(scene.vertices.len(), want);
            assert_eq!(stats.primitives, h as usize - 1);
            assert_sane(&scene, rect, "area-full");
        }

        // 部分电平：有羽化（零 alpha 外沿顶点）且不是 1px 台阶。
        let mut levels = [0.0f32; 14];
        for (i, v) in levels.iter_mut().enumerate() {
            *v = 0.3 + 0.04 * i as f32;
        }
        let bars = bars_with(&levels);
        let rect = Rect::from_xywh(0, 0, 48, 96);
        let (scene, stats) = draw(
            rect,
            &bars,
            SpectrumStyle::Area,
            100,
            SpectrumColorSource::Foreground,
            Theme::DARK,
            None,
            96,
            MotionTier::Full,
        );
        assert_eq!(
            stats.vertices,
            95 * 18,
            "部分电平面积每段 18 顶点（填充 6 + 描边 6 + 羽化 6）"
        );
        assert!(
            scene.vertices.iter().any(|v| v.color[3] == 0.0),
            "面积 crest 自由边应有零 alpha 的羽化外沿顶点"
        );
        let has_fraction = scene.vertices.iter().any(|v| {
            let (x, _) = to_px(&scene, v.ndc);
            let frac = x - x.floor();
            frac > 0.05 && frac < 0.95
        });
        assert!(has_fraction, "crest 顶点应保留子像素小数（否则会出现 1px 台阶）");
        assert_sane(&scene, rect, "area-partial");
    }

    /// 10) 柱状/镜像彻底不画峰值帽：只认实时电平。输入带高 `peaks` 时与不带峰值的输出
    ///     逐顶点一致；实时电平全 0 时不会剩下“浮着的帽”；Full/Reduced/Instant 仅改变
    ///     柱体 alpha 下界（Reduced/Instant 应抬满），不改变图元数/顶点数。
    ///     其他样式在三档下仍能画、仍在 rect 内。
    #[test]
    fn bars_and_mirror_ignore_peaks_and_tiers_only_raise_alpha_floor() {
        let levels = [0.2f32; 14];
        let plain = bars_with(&levels);
        let with_peaks = bars_with_peaks(&levels, &[0.9; 14]);
        for style in [SpectrumStyle::Bars, SpectrumStyle::Mirror] {
            for (rect, vertical) in [(H_RECT, false), (V_RECT, true)] {
                let mut vertex_counts = Vec::new();
                for tier in [MotionTier::Full, MotionTier::Reduced, MotionTier::Instant] {
                    let label = format!("{style:?}/vertical={vertical}/{tier:?}");
                    let (peaked, stats) = draw(
                        rect,
                        &with_peaks,
                        style,
                        100,
                        SpectrumColorSource::Foreground,
                        Theme::DARK,
                        None,
                        96,
                        tier,
                    );
                    let (reference, reference_stats) = draw(
                        rect,
                        &plain,
                        style,
                        100,
                        SpectrumColorSource::Foreground,
                        Theme::DARK,
                        None,
                        96,
                        tier,
                    );
                    assert_eq!(peaked, reference, "{label}: 高 peaks 不得改变任何顶点/颜色（不应有帽）");
                    assert_eq!(stats, reference_stats, "{label}: 高 peaks 不得改变统计");
                    assert_eq!(stats.primitives, 14, "{label}: 每带只有一根柱体，无额外峰值帽");
                    assert_sane(&peaked, rect, &label);
                    vertex_counts.push(peaked.vertices.len());
                    if tier != MotionTier::Full {
                        let min_a = peaked.vertices.iter().map(|v| v.color[3]).fold(1.0f32, f32::min);
                        assert!(min_a > 0.99, "{label}: 降级档柱体 alpha 应抬满，min_a={min_a}");
                    }
                }
                assert!(
                    vertex_counts.windows(2).all(|w| w[0] == w[1]),
                    "{style:?}/vertical={vertical}: 动效档只改 alpha，不应改变顶点数：{vertex_counts:?}"
                );
            }
        }

        // 实时电平全 0、峰值仍高：柱状/镜像不得再单独画“浮着的峰值帽”。
        let spikes_only = bars_with_peaks(&[0.0; 14], &[0.9; 14]);
        for style in [SpectrumStyle::Bars, SpectrumStyle::Mirror] {
            for (rect, vertical) in [(H_RECT, false), (V_RECT, true)] {
                for tier in [MotionTier::Full, MotionTier::Reduced, MotionTier::Instant] {
                    let (scene, stats) = draw(
                        rect,
                        &spikes_only,
                        style,
                        100,
                        SpectrumColorSource::Foreground,
                        Theme::DARK,
                        None,
                        96,
                        tier,
                    );
                    let label = format!("{style:?}/spikes-only/vertical={vertical}/{tier:?}");
                    assert!(scene.vertices.is_empty(), "{label}: 实时电平为 0 时不应有峰值帽");
                    assert_eq!(stats.vertices, 0, "{label}");
                    assert_eq!(stats.primitives, 0, "{label}");
                }
            }
        }

        // 其他样式也覆盖三档（不 panic、在界内、非空）。
        for style in LEGACY_SIX {
            for tier in [MotionTier::Full, MotionTier::Reduced, MotionTier::Instant] {
                let (scene, stats) = draw(
                    V_RECT,
                    &with_peaks,
                    style,
                    80,
                    SpectrumColorSource::Cover,
                    Theme::DARK,
                    Some([10, 200, 180]),
                    96,
                    tier,
                );
                assert!(stats.vertices > 0, "{style:?}/{tier:?} 应非空");
                assert_sane(&scene, V_RECT, &format!("{style:?}/{tier:?}"));
            }
        }
    }

    /// 11) DPI 适配：同一比例下把 rect 按 DPI 放大，六样式都能画且不越界；
    ///     波形线宽随 DPI 变粗；DPI 0 按 96 兜底。
    #[test]
    fn dpi_adaptation_scales_geometry_within_rect() {
        let bars = bars_mixed();
        for style in LEGACY_SIX {
            for dpi in [96u32, 120, 144, 192] {
                let rect = Rect::from_xywh(16, 12, 96 * dpi as i32 / 96, 48 * dpi as i32 / 96);
                let (scene, stats) = draw(
                    rect,
                    &bars,
                    style,
                    100,
                    SpectrumColorSource::Foreground,
                    Theme::DARK,
                    None,
                    dpi,
                    MotionTier::Full,
                );
                let label = format!("{style:?}/dpi={dpi}");
                assert!(stats.vertices > 0, "{label}: 应画出顶点");
                assert_sane(&scene, rect, &label);
            }
        }
        // 竖排 DPI 缩放（rect 按 1.5×）：仍不越界（前六种由 `draw_spectrum` 绘制）。
        for style in LEGACY_SIX {
            let rect = Rect::from_xywh(14, 20, 72, 144);
            let (scene, stats) = draw(
                rect,
                &bars,
                style,
                100,
                SpectrumColorSource::Foreground,
                Theme::DARK,
                None,
                144,
                MotionTier::Full,
            );
            assert!(stats.vertices > 0, "{style:?}/vertical@144 应非空");
            assert_sane(&scene, rect, &format!("{style:?}/vertical@144"));
        }

        // 波形线宽随 DPI 变粗：同一矩形、同一 0.5 电平，192dpi 的 y 跨度应为 96dpi 的 2 倍。
        let half = bars_all(0.5);
        let spread = |dpi: u32| -> f32 {
            let (scene, _) = draw(
                H_RECT,
                &half,
                SpectrumStyle::Wave,
                100,
                SpectrumColorSource::Foreground,
                Theme::DARK,
                None,
                dpi,
                MotionTier::Full,
            );
            let ys: Vec<f32> = scene.vertices.iter().map(|v| to_px(&scene, v.ndc).1).collect();
            ys.iter().fold(f32::NEG_INFINITY, |a, &b| a.max(b)) - ys.iter().fold(f32::INFINITY, |a, &b| a.min(b))
        };
        let s96 = spread(96);
        let s192 = spread(192);
        assert!((s96 - 2.0).abs() < 0.1, "96dpi 波形线宽应为 2px，得 {s96}");
        assert!((s192 - 4.0).abs() < 0.1, "192dpi 波形线宽应为 4px，得 {s192}");

        // DPI 0 → 按 96 兜底，输出逐顶点一致。
        let (a, _) = draw(
            H_RECT,
            &bars,
            SpectrumStyle::Bars,
            100,
            SpectrumColorSource::Foreground,
            Theme::DARK,
            None,
            0,
            MotionTier::Full,
        );
        let (b, _) = draw(
            H_RECT,
            &bars,
            SpectrumStyle::Bars,
            100,
            SpectrumColorSource::Foreground,
            Theme::DARK,
            None,
            96,
            MotionTier::Full,
        );
        assert_eq!(a, b, "dpi=0 应按 96 处理");
    }

    /// 12) 零/负/极小矩形都安全：不 panic、顶点有限、若画了就在 rect 内；形状太小画不下就空。
    #[test]
    fn zero_tiny_and_degenerate_rects_are_safe() {
        let bars = bars_all(1.0);
        let rects = [
            Rect::from_xywh(0, 0, 0, 0),
            Rect::from_xywh(5, 5, 0, 48),
            Rect::from_xywh(5, 5, 48, 0),
            Rect::from_xywh(5, 5, -10, 20),
            Rect::from_xywh(5, 5, 1, 1),
            Rect::from_xywh(5, 5, 2, 2),
            Rect::from_xywh(5, 5, 3, 3),
            Rect::from_xywh(5, 5, 1, 48),
            Rect::from_xywh(5, 5, 48, 1),
            Rect::from_xywh(5, 5, 2, 30),
            Rect::from_xywh(5, 5, 30, 2),
            Rect::from_xywh(5, 5, 7, 9),
            Rect::from_xywh(5, 5, 9, 7),
            Rect::from_xywh(300, 250, 180, 70),
        ];
        for style in SpectrumStyle::ALL {
            for rect in rects {
                for tier in [MotionTier::Full, MotionTier::Instant] {
                    let (scene, stats) = draw(
                        rect,
                        &bars,
                        style,
                        100,
                        SpectrumColorSource::Foreground,
                        Theme::DARK,
                        None,
                        96,
                        tier,
                    );
                    let label = format!("{style:?}/{rect:?}/{tier:?}");
                    assert_sane(&scene, rect, &label);
                    assert_eq!(stats.vertices, scene.vertices.len(), "{label}");
                }
            }
        }
    }

    /// 13) 极端柱数：`count` 比可用像素还大时槽位截断、不越界；`count` 超过数组长度时按数组长度截。
    #[test]
    fn extreme_band_counts_never_overflow() {
        let mut huge = Bars {
            count: 200,
            ..Bars::default()
        }; // 超出 levels/peaks 数组长度（32）
        for i in 0..32 {
            huge.levels[i] = 1.0;
            huge.peaks[i] = 1.0;
        }
        for style in LEGACY_SIX {
            let (scene, stats) = draw(
                H_RECT,
                &huge,
                style,
                100,
                SpectrumColorSource::Foreground,
                Theme::DARK,
                None,
                96,
                MotionTier::Full,
            );
            assert!(stats.vertices > 0, "{style:?}: 32 带满电平应画出顶点");
            assert_sane(&scene, H_RECT, &format!("{style:?}/count=200"));

            // 32 带挤进 24px 长边：槽位比柱数还密，必须截断且不越界。
            let tiny = Rect::from_xywh(20, 10, 24, 48);
            let mut dense = Bars {
                count: 32,
                ..Bars::default()
            };
            for i in 0..32 {
                dense.levels[i] = 0.8;
                dense.peaks[i] = 0.9;
            }
            let (scene, stats) = draw(
                tiny,
                &dense,
                style,
                100,
                SpectrumColorSource::Foreground,
                Theme::DARK,
                None,
                96,
                MotionTier::Full,
            );
            assert_sane(&scene, tiny, &format!("{style:?}/dense"));
            if style != SpectrumStyle::Bars {
                // Bars 的 1px 槽位在 step<4 时无 gap，仍应有几何；其余样式同样至少画出一部分。
                assert!(stats.vertices > 0, "{style:?}: 32 带挤进 24px 仍应画出能放下的部分");
            }
        }
    }

    // ---- 批次 8 三修复之二：Foreground 显式 RGB 覆盖（foreground_rgb） ----

    /// `resolve_rgb_with_fg`：Foreground 来源有覆盖时用覆盖色，否则走主题前景色；
    /// Cover 来源不受覆盖影响（仍取封面主色/回落）。
    #[test]
    fn foreground_rgb_overrides_foreground_source_only() {
        let lit = [255, 170, 60];
        let accent = [18, 42, 96];
        for theme in [Theme::DARK, Theme::LIGHT] {
            assert_eq!(
                resolve_rgb_with_fg(&theme, Some(accent), SpectrumColorSource::Foreground, Some(lit)),
                lit,
                "Foreground 来源必须优先用歌词已唱配置色"
            );
            assert_eq!(
                resolve_rgb_with_fg(&theme, Some(accent), SpectrumColorSource::Foreground, None),
                resolve_rgb(&theme, Some(accent), SpectrumColorSource::Foreground),
                "无覆盖时与旧前景解析逐字节一致"
            );
            assert_eq!(
                resolve_rgb_with_fg(&theme, Some(accent), SpectrumColorSource::Cover, Some(lit)),
                accent,
                "Cover 来源不受 foreground_rgb 影响"
            );
            assert_eq!(
                resolve_rgb_with_fg(&theme, None, SpectrumColorSource::Cover, Some(lit)),
                resolve_rgb(&theme, None, SpectrumColorSource::Cover),
                "Cover 无有效主色时回落主题前景色，不被覆盖色取代"
            );
        }
    }

    /// 真实绘制路径：`SpectrumPaint.foreground_rgb` 必须落到 `stats.color` 与每个非透明顶点，
    /// 只改颜色不改几何；Cover 来源保持封面主色。
    #[test]
    fn foreground_rgb_paint_colors_foreground_bars_but_not_cover_source() {
        let bars = bars_mixed();
        let accent = [18u8, 42, 96];
        let want = [255u8, 170, 60];
        let fg_cfg = |style| cfg(style, 100, SpectrumColorSource::Foreground);
        for style in LEGACY_SIX {
            let mut scene_on = Scene::new(480, 320);
            let stats_on = draw_spectrum(
                &mut scene_on,
                &SpectrumPaint {
                    foreground_rgb: Some(want),
                    ..paint(
                        H_RECT,
                        &bars,
                        fg_cfg(style),
                        Theme::DARK,
                        Some(accent),
                        96,
                        MotionTier::Full,
                    )
                },
            );
            assert_eq!(
                stats_on.color, want,
                "{style:?}: Foreground + foreground_rgb 应使用歌词已唱色"
            );
            let mut opaque = 0usize;
            for v in &scene_on.vertices {
                if v.color[3] <= 0.01 {
                    continue;
                }
                opaque += 1;
                for ch in 0..3 {
                    let got = v.color[ch] / v.color[3];
                    let expect = want[ch] as f32 / 255.0;
                    assert!(
                        (got - expect).abs() < 0.01,
                        "{style:?}: 顶点通道 {ch} 色相 {got:.3} 应等于覆盖色 {expect:.3}"
                    );
                }
            }
            assert!(opaque > 0, "{style:?}: 应有非透明顶点");

            // 同一构造去掉覆盖 ⇒ 旧前景色（白）。
            let mut scene_off = Scene::new(480, 320);
            let stats_off = draw_spectrum(
                &mut scene_off,
                &SpectrumPaint {
                    foreground_rgb: None,
                    ..paint(
                        H_RECT,
                        &bars,
                        fg_cfg(style),
                        Theme::DARK,
                        Some(accent),
                        96,
                        MotionTier::Full,
                    )
                },
            );
            assert_eq!(stats_off.color, [255, 255, 255], "{style:?}: 无覆盖时必须是主题前景色");
            assert_eq!(
                stats_off.vertices, stats_on.vertices,
                "{style:?}: 覆盖只改颜色、不改几何"
            );

            // Cover 来源：覆盖色不生效，仍直取原始封面主色。
            let cover_paint = SpectrumPaint {
                foreground_rgb: Some(want),
                ..paint(
                    H_RECT,
                    &bars,
                    cfg(style, 100, SpectrumColorSource::Cover),
                    Theme::DARK,
                    Some(accent),
                    96,
                    MotionTier::Full,
                )
            };
            let mut scene_cover = Scene::new(480, 320);
            let stats_cover = draw_spectrum(&mut scene_cover, &cover_paint);
            assert_eq!(stats_cover.color, accent, "{style:?}: Cover 来源不受覆盖色影响");
            assert_eq!(
                stats_cover.vertices, stats_on.vertices,
                "{style:?}: 两种来源的几何应一致"
            );
        }
    }

    /// v2.1 §3.3：四边物理基线（Bottom/Top/Left/Right）各样式生长方向正确。
    #[test]
    fn v21_four_edge_physical_baselines() {
        let levels = [1.0f32; 14];
        let bars = bars_with(&levels);
        for style in [
            SpectrumStyle::Bars,
            SpectrumStyle::Wave,
            SpectrumStyle::Pixels,
            SpectrumStyle::Dots,
            SpectrumStyle::Area,
        ] {
            for edge in [
                TaskbarEdge::Bottom,
                TaskbarEdge::Top,
                TaskbarEdge::Left,
                TaskbarEdge::Right,
            ] {
                let (rect, vertical) = match edge {
                    TaskbarEdge::Bottom | TaskbarEdge::Top => (Rect::from_xywh(0, 0, 96, 48), false),
                    TaskbarEdge::Left | TaskbarEdge::Right => (Rect::from_xywh(0, 0, 48, 96), true),
                };
                let mut p = paint(
                    rect,
                    &bars,
                    cfg(style, 50, SpectrumColorSource::Foreground),
                    Theme::DARK,
                    None,
                    96,
                    MotionTier::Full,
                );
                p.edge = edge;
                let mut scene = Scene::new(96, 96);
                let stats = draw_spectrum(&mut scene, &p);
                let label = format!("{style:?}/{edge:?}");
                assert!(stats.vertices > 0, "{label}: 应有几何");
                assert!(
                    (stats.max_extent_px - 24).abs() <= 2,
                    "{label}: 50% 高度 → 跨度约 24px，实得 {}",
                    stats.max_extent_px
                );
                let half = 24.0f32;
                for v in &scene.vertices {
                    if style == SpectrumStyle::Pixels && v.color[3] <= 36.5 / 255.0 {
                        continue;
                    }
                    let (x, y) = to_px(&scene, v.ndc);
                    match edge {
                        TaskbarEdge::Bottom => {
                            assert!(y >= half - 2.0 && y <= 48.0 + 0.5, "{label}: Bottom 向上长，y={y}")
                        }
                        TaskbarEdge::Top => {
                            assert!(y >= -0.5 && y <= half + 2.0, "{label}: Top 向下长，y={y}")
                        }
                        TaskbarEdge::Left => {
                            assert!(x >= -0.5 && x <= half + 2.0, "{label}: Left 向右长，x={x}")
                        }
                        TaskbarEdge::Right => {
                            assert!(x >= half - 2.0 && x <= 48.0 + 0.5, "{label}: Right 向左长，x={x}")
                        }
                    }
                    let _ = vertical;
                }
            }
        }
    }

    /// v2.1 §3.3：像素柱格子亮度与 level 单调对应；低电平不画满基线格，刻度 ≤36 且与亮柱 ≥4 倍差。
    #[test]
    fn v21_pixels_cell_brightness_is_monotonic_and_low_level_tick_only() {
        let base = bar_base_alpha_for(MotionTier::Full, BAR_BASE_ALPHA);
        let rows = 12usize;
        assert_eq!(pixel_cell_alpha(0.0, 0, rows, base), 0, "静息不点亮整格");
        assert_eq!(pixel_cell_alpha(0.02, 0, rows, base), 0, "低于 0.5/rows 不点亮整格");
        let a_low = pixel_cell_alpha(0.2, 0, rows, base) as f32;
        let a_mid = pixel_cell_alpha(0.5, 0, rows, base) as f32;
        let a_high = pixel_cell_alpha(1.0, 0, rows, base) as f32;
        assert!(
            a_low < a_mid && a_mid < a_high,
            "同一格亮度应随 level 单调：{a_low}<{a_mid}<{a_high}"
        );
        // 小数格按填充比例渐变：0.25×12=3 格整亮、无小数；0.2×12=2.4 → 第 2 格为 0.4 填充。
        let full = pixel_cell_alpha(0.2, 1, rows, base) as f32;
        let partial = pixel_cell_alpha(0.2, 2, rows, base) as f32;
        assert!(
            partial > 0.0 && partial < full,
            "顶部小数格应渐变压低：{partial} vs {full}"
        );
        assert!(
            a_high >= (PIXEL_BASELINE_TICK_ALPHA as f32) * 4.0,
            "亮柱亮度与刻度应拉开 ≥4 倍：{a_high} vs tick={PIXEL_BASELINE_TICK_ALPHA}"
        );
        // 低电平整柱绘制只产生基线刻度（alpha ≤36）且不产生整格。
        let bars = bars_with(&[0.02f32; 14]);
        let mut scene = Scene::new(96, 48);
        let stats = draw_spectrum(
            &mut scene,
            &paint(
                Rect::from_xywh(0, 0, 96, 48),
                &bars,
                cfg(SpectrumStyle::Pixels, 100, SpectrumColorSource::Foreground),
                Theme::DARK,
                None,
                96,
                MotionTier::Full,
            ),
        );
        assert!(stats.vertices > 0);
        for v in &scene.vertices {
            assert!(
                v.color[3] <= 36.5 / 255.0,
                "低电平不应出现亮格，顶点 alpha={}",
                v.color[3] * 255.0
            );
        }
    }
}
