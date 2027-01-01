// SPDX-License-Identifier: GPL-3.0-only
//! 批次 6：歌词海报与状态微交互。
//!
//! 本模块只放**纯逻辑与网格构建**，不碰 `Session` 状态机：
//!
//! 1. **hover 时间小字**（`lyrics.hover_time`，默认关）：指针在媒体条/封面上连续停留
//!    400 ms 后，在歌词右侧安全位（静水右对齐 x=474，垂直居中 y=24）
//!    160 ms 淡入显示 `已播 / 总长`；移出 200 ms 淡出（从当前 opacity 出发，可被再次
//!    hover 打断）；总时长未知/无曲目/无会话不显示；减少动效即时显隐。
//! 2. **无歌词兜底 / 纯音乐**：歌名（21/700）+ 歌手（19/500）两级字；纯音乐
//!    `♪ 纯音乐` 居中。这里提供文本判定 helper，排版在 `session::build_lyrics_with_motion`。
//!
//! 交互与动效参数以本文件实现和单测为准。

use std::time::{Duration, Instant};

use meowody_core::{MediaBarScene, Rect, ScrimSpec, px_from_epx};
use meowody_lyrics::{LyricsBundle, TrackIdentity, is_instrumental_prompt};
use meowody_render::{Rgba8, Scene, TextItem};

// ───────────────────────────── 自动柔罩（L0） ─────────────────────────────

/// 预乘 RGBA（`push_triangle_f32_premul` 要求逐顶点颜色已预乘）。
fn premul(rgb: [u8; 3], alpha: f32) -> [f32; 4] {
    let a = alpha.clamp(0.0, 1.0);
    [
        rgb[0] as f32 / 255.0 * a,
        rgb[1] as f32 / 255.0 * a,
        rgb[2] as f32 / 255.0 * a,
        a,
    ]
}

/// 柔罩网格三角形：`(a, b, c, [color_a, color_b, color_c])`，顶点为像素坐标、颜色为预乘 RGBA。
pub type ScrimTriangle = ((f32, f32), (f32, f32), (f32, f32), [[f32; 4]; 3]);

/// 柔罩采用 9×9 顶点（8×8 格、128 个三角形），贴合 smoothstep 羽化曲线；
/// 两端渐变带各有 3 段，中间平台保持恒 1。
pub const SCRIM_GRID: usize = 9;
/// 柔罩三角形数：8×8 格 × 2。
pub const SCRIM_TRIANGLES: usize = (SCRIM_GRID - 1) * (SCRIM_GRID - 1) * 2;

fn scrim_smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// 单轴顶点坐标与掩码：平台 [start,end] 内为 1，tip 外扩 pad 处仍为 1，
/// 再向外 feather 内按 smoothstep 降至 0。
fn scrim_axis(start: f32, end: f32, pad: f32, feather: f32) -> ([f32; SCRIM_GRID], [f32; SCRIM_GRID]) {
    let inner_lo = start - pad;
    let inner_hi = end + pad;
    if feather <= 0.0 {
        let xs = std::array::from_fn(|i| inner_lo + (inner_hi - inner_lo) * i as f32 / (SCRIM_GRID - 1) as f32);
        return (xs, [1.0; SCRIM_GRID]);
    }
    let xs = [
        inner_lo - feather,
        inner_lo - feather * (2.0 / 3.0),
        inner_lo - feather * (1.0 / 3.0),
        inner_lo,
        (inner_lo + inner_hi) * 0.5,
        inner_hi,
        inner_hi + feather * (1.0 / 3.0),
        inner_hi + feather * (2.0 / 3.0),
        inner_hi + feather,
    ];
    let low = scrim_smoothstep(1.0 / 3.0);
    let high = scrim_smoothstep(2.0 / 3.0);
    let masks = [0.0, low, high, 1.0, 1.0, 1.0, high, low, 0.0];
    (xs, masks)
}

/// 构建柔罩网格（9×9，128 三角形）：`(a, b, c, [color_a, color_b, color_c])`。
///
/// 几何：`rect` 先外扩 `pad_epx` 得平台，再外扩 `feather_epx` 得外框；
/// 顶点色为 `rgb · alpha · mask(x) · mask(y) · weight · platform_alpha`（预乘）。
/// 横排/竖排统一按矩形生成，不依赖场景方向。alpha 为 0（或无可画面积）时不产生顶点。
pub fn scrim_mesh(dpi: u32, rect: Rect, scrim: ScrimSpec, weight: f32, platform_alpha: f32) -> Vec<ScrimTriangle> {
    if rect.w <= 0
        || rect.h <= 0
        || !weight.is_finite()
        || weight <= 0.0
        || !platform_alpha.is_finite()
        || platform_alpha <= 0.0
    {
        return Vec::new();
    }
    let alpha = if scrim.alpha.is_finite() {
        scrim.alpha.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if alpha <= 0.0 {
        return Vec::new();
    }
    let pad_epx = if scrim.pad_epx.is_finite() {
        scrim.pad_epx.max(0.0)
    } else {
        0.0
    };
    let feather_epx = if scrim.feather_epx.is_finite() {
        scrim.feather_epx.max(0.0)
    } else {
        0.0
    };
    let scale = dpi as f32 / 96.0;
    let pad = pad_epx * scale;
    let feather = feather_epx * scale;
    let (xs, x_mask) = scrim_axis(rect.x as f32, rect.right() as f32, pad, feather);
    let (ys, y_mask) = scrim_axis(rect.y as f32, rect.bottom() as f32, pad, feather);

    let k = alpha * weight.clamp(0.0, 1.0) * platform_alpha.clamp(0.0, 1.0);
    let color = |ix: usize, iy: usize| -> [f32; 4] { premul(scrim.rgb, (x_mask[ix] * y_mask[iy] * k).clamp(0.0, 1.0)) };
    let mut out = Vec::with_capacity(SCRIM_TRIANGLES);
    for iy in 0..SCRIM_GRID - 1 {
        for ix in 0..SCRIM_GRID - 1 {
            let p00 = (xs[ix], ys[iy]);
            let p10 = (xs[ix + 1], ys[iy]);
            let p01 = (xs[ix], ys[iy + 1]);
            let p11 = (xs[ix + 1], ys[iy + 1]);
            let c00 = color(ix, iy);
            let c10 = color(ix + 1, iy);
            let c01 = color(ix, iy + 1);
            let c11 = color(ix + 1, iy + 1);
            out.push((p00, p01, p10, [c00, c01, c10]));
            out.push((p10, p01, p11, [c10, c01, c11]));
        }
    }
    out
}

/// v2.2 L0：画自动柔罩（DPI 感知）。权重只乘本图形，不依赖
/// `backdrop_alpha`。
#[allow(clippy::too_many_arguments)]
pub fn draw_lyric_scrim_dpi(
    scene: &mut Scene,
    dpi: u32,
    rect: Rect,
    scrim: ScrimSpec,
    weight: f32,
    platform_alpha: f32,
) {
    for (a, b, c, colors) in scrim_mesh(dpi, rect, scrim, weight, platform_alpha) {
        scene.push_triangle_f32_premul(a, b, c, colors);
    }
}

// ───────────────────────────── hover 时间小字（§6.2） ─────────────────────────────

/// 悬停停留（dwell）时长：400 ms。
pub const HOVER_TIME_DWELL_MS: u64 = 400;
/// 淡入时长：160 ms。
pub const HOVER_TIME_FADE_IN_MS: f32 = 160.0;
/// 淡出时长：200 ms。
pub const HOVER_TIME_FADE_OUT_MS: f32 = 200.0;
/// 字号 11 Epx。
pub const HOVER_TIME_FONT_EPX: i32 = 11;
/// 垂直中心 y = 24 Epx（两行歌词块中线）。
pub const HOVER_TIME_CENTER_Y_EPX: i32 = 24;
/// 右对齐位：静水 x = 474 Epx（右安全 6 Epx）。
pub const HOVER_TIME_RIGHT_STILLWATER_EPX: i32 = 474;
/// 右对齐文本框宽度（Epx）：只需容纳 `00:00 / 00:00`（11 Epx ≈ 90 px），给足余量。
pub const HOVER_TIME_BOX_WIDTH_EPX: i32 = 160;
/// 歌词右缘静态渐隐带：16 Epx。
pub const HOVER_BAND_EPX: f32 = 16.0;
/// hover 时间显示时歌词右缘渐隐带：84 Epx。
pub const HOVER_BAND_EXPANDED_EPX: f32 = 84.0;

/// 歌词右缘渐隐带宽度：随 hover 时间 alpha 在 16 → 84 Epx 之间线性过渡
/// （与 160 ms 淡入同步；减少动效下 alpha 只有 0/1，即 16 或 84）。
pub fn hover_band_epx(alpha: f32) -> f32 {
    HOVER_BAND_EPX + (HOVER_BAND_EXPANDED_EPX - HOVER_BAND_EPX) * alpha.clamp(0.0, 1.0)
}

/// 格式化 hover 时间：`elapsed / total`。
///
/// - 总时长未知（`duration == ZERO`）→ `None`（无会话 / 直播 / 无曲目都不显示）；
/// - 总时长 ≥ 1 小时 → `h:mm:ss`（时位不补零）；否则 `mm:ss`（两位补零）；
/// - `position` 夹到 `duration` 内。
pub fn format_hover_time(position: Duration, duration: Duration) -> Option<String> {
    if duration.is_zero() {
        return None;
    }
    let total = duration.as_secs();
    let elapsed = position.as_secs().min(total);
    let fmt = |secs: u64| -> String {
        if total >= 3600 {
            format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
        } else {
            format!("{:02}:{:02}", secs / 60, secs % 60)
        }
    };
    Some(format!("{} / {}", fmt(elapsed), fmt(total)))
}

/// hover 时间颜色（`MEDIA_BAR_SPEC` §6.2 / §6.3）。
///
/// - 静水深 `rgba(255,255,255,.78)`；静水浅 `rgba(15,22,32,.62)`；
/// - 高对比：深 → `#FFF`、浅 → `#000`（全不透明）。
pub fn hover_time_color(scene: MediaBarScene, dark: bool, high_contrast: bool) -> Rgba8 {
    if high_contrast {
        return if dark {
            Rgba8::rgb(255, 255, 255)
        } else {
            Rgba8::rgb(0, 0, 0)
        };
    }
    match scene {
        MediaBarScene::Stillwater => {
            if dark {
                Rgba8::rgba(255, 255, 255, 199)
            } else {
                Rgba8::rgba(15, 22, 32, 158)
            }
        }
    }
}

/// hover 时间小字的排版矩形与字号：右对齐到 474 Epx，垂直中心 y=24 Epx。
///
/// 返回 `(rect, font_px)`；`rect` 的高度取 `font_px`（与墨迹度量一致：DengXian 的
/// 实际墨迹相对行顶 +0..font_px−1），使墨迹中心正好落在 24 Epx 上。
pub fn hover_time_layout(dpi: u32, scene: MediaBarScene) -> (Rect, f32) {
    let right_epx = match scene {
        MediaBarScene::Stillwater => HOVER_TIME_RIGHT_STILLWATER_EPX,
    };
    let font_px = px_from_epx(HOVER_TIME_FONT_EPX, dpi).max(1) as f32;
    let box_w = px_from_epx(HOVER_TIME_BOX_WIDTH_EPX, dpi).max(1);
    let right = px_from_epx(right_epx, dpi);
    let center_y = px_from_epx(HOVER_TIME_CENTER_Y_EPX, dpi) as f32;
    let top = (center_y - font_px / 2.0).round() as i32;
    (
        Rect::from_xywh(right - box_w, top, box_w, font_px.round().max(1.0) as i32),
        font_px,
    )
}

/// 把「横排设计坐标系」里的 hover 时间矩形换算到**当前朝向的最终场景坐标**。
///
/// # 为什么需要它（批次 12 真机缺陷）
///
/// `hover_time_layout` 给的是横排 480×48 设计坐标（例如 x=314..474、y=19..30）。
/// 竖排任务栏上，`vertical == false` 的文字项会进 `text_rot` 旋转层，该层约定
/// `item.rect` 必须是**最终屏幕朝向坐标** —— `text.rs::prepare` 会把它
/// `unrotate_rect` 回中间横向纹理坐标系再排版（见 `unrotate_rect` 的文档）。
/// 批次 6 直接把横排坐标塞进竖排场景，`unrotate_rect(90°, 48×480)` 得到
/// `(19, −426, 11, 160)` 这种越界矩形，glyphon 的 `TextBounds` 上下界倒置 → 静默不画。
/// 真机表现：左竖排任务栏上 `hover_time = true`、指针停在条上 1.5 s，hover 时间小字
/// 永不出现；同一份代码在横排底部任务栏上正常（横排 `rotation_deg == 0`，rect 原样使用）。
///
/// 映射是 `unrotate_rect` 的逆（`host_w`/`host_h` 是**最终场景**尺寸；左/右竖排时
/// `host_w` 是任务栏厚度 48，`host_h` 是长边 480）：
/// - 左侧任务栏 `rotation_deg = 90`：`dst = (host_w − (y + h), x, h, w)`；
/// - 右侧任务栏 `rotation_deg = -90`：`dst = (y, host_h − (x + w), h, w)`；
/// - 横排 `rotation_deg = 0`：原样返回。
pub fn orient_hover_time_rect(logical: Rect, rotation_deg: i32, host_w: i32, host_h: i32) -> Rect {
    if rotation_deg > 0 {
        Rect::from_xywh(host_w - (logical.y + logical.h), logical.x, logical.h, logical.w)
    } else if rotation_deg < 0 {
        Rect::from_xywh(logical.y, host_h - (logical.x + logical.w), logical.h, logical.w)
    } else {
        logical
    }
}

/// 把 hover 时间小字推进 `Scene`（在歌词之后、hover 底板之前调用）。
///
/// 无底板 / 无进度条；`alpha` 为 `HoverTimeState::alpha()`（0..=1）。
/// `rotation_deg` / `host_w` / `host_h`：当前朝向与最终场景尺寸；竖排时用
/// [`orient_hover_time_rect`] 把设计坐标换算成旋转层的最终坐标（批次 12 修复）。
#[allow(clippy::too_many_arguments)]
pub fn draw_hover_time(
    scene: &mut Scene,
    text: &str,
    dpi: u32,
    scene_kind: MediaBarScene,
    dark: bool,
    high_contrast: bool,
    alpha: f32,
    rotation_deg: i32,
    host_w: i32,
    host_h: i32,
) {
    let alpha = alpha.clamp(0.0, 1.0);
    if alpha <= 0.0 || text.is_empty() {
        return;
    }
    let (logical, font_px) = hover_time_layout(dpi, scene_kind);
    let rect = orient_hover_time_rect(logical, rotation_deg, host_w, host_h);
    let color = hover_time_color(scene_kind, dark, high_contrast);
    let alpha_u8 = (color.a as f32 * alpha).round().clamp(0.0, 255.0) as u8;
    if alpha_u8 == 0 {
        return;
    }
    let item = TextItem::new(text.to_string(), font_px, font_px, color.with_alpha(alpha_u8), rect)
        .with_medium()
        .with_align_ratio(1.0)
        .with_single_line(true);
    scene.push_text(item);
}

/// 推进 hover 时间状态机的本帧输入。
#[derive(Debug, Clone, Copy)]
pub struct HoverTimeInput<'a> {
    /// `lyrics.hover_time && lyrics.enabled`（开关关时不显示任何时间）。
    pub enabled: bool,
    /// 指针停在媒体条（或封面）上（`pointer_inside && hover != Outside`）。
    pub hovered: bool,
    /// 减少动效（`MotionTier != Full`）：直接显隐，不做淡入淡出。
    pub reduced_motion: bool,
    /// 当前播放位置（与进度同源，暂停时冻结）。
    pub position: Duration,
    /// 曲目总时长（`ZERO` = 未知 → 不显示）。
    pub duration: Duration,
    /// 当前曲目身份（切歌 → 重置）。
    pub track: &'a TrackIdentity,
}

/// hover 时间小字状态机（dwell → 淡入 → 淡出 → 可被再次 hover 打断）。
///
/// 时间文字只在「秒变化 / 跳转 / 切歌」时更新：`text()` 返回缓存字符串，
/// `build_scene` 直接读取，不按 20 Hz 重排文字。
#[derive(Debug, Clone, Default)]
pub struct HoverTimeState {
    hovering: bool,
    hover_since: Option<Instant>,
    revealed: bool,
    alpha: f32,
    text: Option<String>,
    last_frame: Option<Instant>,
    track: Option<TrackIdentity>,
}

impl HoverTimeState {
    /// 当前不透明度（0..=1）。
    pub fn alpha(&self) -> f32 {
        self.alpha
    }

    /// 当前要显示的文字（`None` = 不显示）。
    pub fn text(&self) -> Option<&str> {
        self.text.as_deref()
    }

    /// 是否已揭示（dwell 已满）。
    #[cfg(test)]
    pub fn is_revealed(&self) -> bool {
        self.revealed
    }

    /// 是否正在 hover（指针在条上且开关开）。
    #[cfg(test)]
    pub fn is_hovering(&self) -> bool {
        self.hovering
    }

    /// 是否还有未完成的动画/计时（用于 `busy` 唤醒判定）。
    ///
    /// - hover 中但还没揭示（等 400 ms dwell）或淡入未到 1.0 → 忙；
    /// - 已移出但还在淡出（alpha > 0）→ 忙；
    /// - 已揭示且 alpha=1（或完全隐藏且未 hover）→ 不忙。
    pub fn busy(&self) -> bool {
        (self.hovering && (!self.revealed || self.alpha < 1.0)) || (!self.hovering && self.alpha > 0.0)
    }

    /// 完全复位（切歌 / 关闭开关 / 隐藏）。
    pub fn reset(&mut self) {
        self.hovering = false;
        self.hover_since = None;
        self.revealed = false;
        self.alpha = 0.0;
        self.text = None;
        self.last_frame = None;
        self.track = None;
    }

    /// 推进一帧；返回状态是否有变化（调用方据此置 `needs_redraw`）。
    ///
    /// 行为：
    /// 1. 曲目身份变化 → 完全复位（随后若仍 hovered 重新从当前帧起算 400 ms）；
    /// 2. 开关关 / 时长未知 → 立即清空；
    /// 3. hover 连续满 400 ms → `revealed`，按 160 ms 线性淡入到 1；
    /// 4. 移出 → 按 200 ms 从当前 alpha 线性淡出到 0；淡出途中再次 hover →
    ///    立即从当前 alpha 淡入（不重新 dwell，可被打断）；
    /// 5. 减少动效：显隐即时（alpha 直接 0/1）；
    /// 6. `alpha > 0` 时按当前 position/duration 重算文字（秒变化才变字符串；
    ///    暂停时 position 冻结 → 文字不动；seek 立即反映）。
    pub fn update(&mut self, now: Instant, input: HoverTimeInput<'_>) -> bool {
        let mut changed = false;

        // 1) 切歌 → 全部复位；把新曲目记下来。
        if self.track.as_ref() != Some(input.track) {
            let had = self.track.is_some() || self.hovering || self.revealed || self.alpha > 0.0 || self.text.is_some();
            self.reset();
            self.track = Some(input.track.clone());
            if had {
                changed = true;
            }
        }

        let dt = match self.last_frame {
            Some(prev) => now.saturating_duration_since(prev).as_secs_f32().clamp(0.0, 0.25),
            None => 0.0,
        };
        self.last_frame = Some(now);

        // 2) 关掉 / 时长未知 → 立即隐藏。
        let active = input.enabled && !input.duration.is_zero();
        if !active {
            if self.hovering || self.revealed || self.alpha > 0.0 || self.text.is_some() || self.hover_since.is_some() {
                self.hovering = false;
                self.hover_since = None;
                self.revealed = false;
                self.alpha = 0.0;
                self.text = None;
                changed = true;
            }
            return changed;
        }

        // 3) hover 进入 / 离开。
        if input.hovered {
            if !self.hovering {
                self.hovering = true;
                self.hover_since = Some(now);
                // 淡出途中再次 hover：从当前 opacity 直接淡入（可被打断）；否则重新 dwell。
                self.revealed = self.alpha > 0.0;
                changed = true;
            }
            if !self.revealed
                && let Some(since) = self.hover_since
                && now.saturating_duration_since(since).as_millis() >= HOVER_TIME_DWELL_MS as u128
            {
                self.revealed = true;
                changed = true;
            }
        } else if self.hovering {
            self.hovering = false;
            self.hover_since = None;
            self.revealed = false;
            changed = true;
        }

        // 4) alpha 推进（160 ms 淡入 / 200 ms 淡出；减少动效即时）。
        let target = if self.hovering && self.revealed { 1.0 } else { 0.0 };
        if (self.alpha - target).abs() > f32::EPSILON {
            if input.reduced_motion {
                self.alpha = target;
            } else if target > self.alpha {
                self.alpha = (self.alpha + dt * 1000.0 / HOVER_TIME_FADE_IN_MS).min(1.0);
            } else {
                self.alpha = (self.alpha - dt * 1000.0 / HOVER_TIME_FADE_OUT_MS).max(0.0);
            }
            changed = true;
        }

        // 5) 文字：仅 alpha>0 时存在；按当前 position/duration 重算（秒变化才变）。
        if self.alpha > 0.0 {
            let next = format_hover_time(input.position, input.duration);
            if self.text != next {
                self.text = next;
                changed = true;
            }
        } else if self.text.is_some() {
            self.text = None;
            changed = true;
        }

        changed
    }
}

// ───────────────────────────── 无歌词兜底 / 纯音乐（§5.6） ─────────────────────────────

/// 纯音乐占位文案（`♪ ` + 全角间隔后「纯音乐」；`MEDIA_BAR_SPEC` §5.6）。
pub const INSTRUMENTAL_LINE: &str = "♪ 纯音乐";
/// 歌名缺失时的兜底标题。
pub const UNKNOWN_TITLE: &str = "未知歌曲";

/// 无歌词时的两级兜底文字：`(标题, 可选歌手)`。
///
/// - 标题为空/纯空白 → `未知歌曲`；
/// - 歌手为空/纯空白 → `None`（只显示标题一行，垂直居中）；
/// - 标题/歌手两端空白会被 trim。
pub fn fallback_lines(title: &str, artist: &str) -> (String, Option<String>) {
    let title = title.trim();
    let artist = artist.trim();
    let l1 = if title.is_empty() {
        UNKNOWN_TITLE.to_string()
    } else {
        title.to_string()
    };
    let l2 = if artist.is_empty() {
        None
    } else {
        Some(artist.to_string())
    };
    (l1, l2)
}

/// 一组歌词行文本是否「只有纯音乐提示行」。
///
/// - 至少有一行非空文本，且**每一行**非空文本都是纯音乐提示
///   （`纯音乐，请欣赏` / `此歌曲为没有填词的纯音乐` 等，见 `is_instrumental_prompt`）→ `true`；
/// - 任何一行是真正的歌词 → `false`；
/// - 全部为空行 → `false`（那是「无歌词」而不是「纯音乐」）。
pub fn lines_are_instrumental<'a>(texts: impl IntoIterator<Item = &'a str>) -> bool {
    let mut any_prompt = false;
    for raw in texts {
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        if is_instrumental_prompt(t) {
            any_prompt = true;
        } else {
            return false;
        }
    }
    any_prompt
}

/// 歌词包是否属于「纯音乐」（只有提示行、没有真正歌词）。
pub fn bundle_is_instrumental(bundle: &LyricsBundle) -> bool {
    lines_are_instrumental(bundle.lyrics.lines.iter().map(|l| l.text.as_str()))
}

/// 歌词包是否完全没有任何可显示的歌词行（无歌词 → 歌名/歌手兜底）。
pub fn bundle_has_no_lyrics(bundle: &LyricsBundle) -> bool {
    !bundle.lyrics.lines.iter().any(|l| !l.text.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dur(secs: f64) -> Duration {
        Duration::from_secs_f64(secs)
    }

    fn track(title: &str) -> TrackIdentity {
        TrackIdentity::new(None, title, "歌手")
    }

    fn input<'a>(
        enabled: bool,
        hovered: bool,
        reduced_motion: bool,
        position: Duration,
        duration: Duration,
        track: &'a TrackIdentity,
    ) -> HoverTimeInput<'a> {
        HoverTimeInput {
            enabled,
            hovered,
            reduced_motion,
            position,
            duration,
            track,
        }
    }

    // ── 柔罩测试辅助 ──────────────────────────────────────────────────────

    fn vertex_at(mesh: &[ScrimTriangle], x: f32, y: f32) -> [f32; 4] {
        for (a, b, c, cols) in mesh {
            for (p, col) in [(a, cols[0]), (b, cols[1]), (c, cols[2])] {
                if (p.0 - x).abs() < 0.01 && (p.1 - y).abs() < 0.01 {
                    return col;
                }
            }
        }
        panic!("no vertex at ({x}, {y})");
    }

    /// 在网格三角形内按重心坐标线性插值 alpha（模拟 GPU 对顶点色的线性插值），
    /// 这样不必只盯着网格顶点，也能验证羽化带中点的透明度。
    fn alpha_at(mesh: &[ScrimTriangle], x: f32, y: f32) -> f32 {
        for (a, b, c, cols) in mesh {
            let det = (b.1 - c.1) * (a.0 - c.0) + (c.0 - b.0) * (a.1 - c.1);
            if det.abs() < 1e-9 {
                continue;
            }
            let l1 = ((b.1 - c.1) * (x - c.0) + (c.0 - b.0) * (y - c.1)) / det;
            let l2 = ((c.1 - a.1) * (x - c.0) + (a.0 - c.0) * (y - c.1)) / det;
            let l3 = 1.0 - l1 - l2;
            if l1 >= -1e-4 && l2 >= -1e-4 && l3 >= -1e-4 {
                return l1 * cols[0][3] + l2 * cols[1][3] + l3 * cols[2][3];
            }
        }
        panic!("no triangle covers ({x}, {y})");
    }

    // ── L0 自动柔罩 ────────────────────────────────────────────────────────

    #[test]
    fn scrim_mesh_covers_rect_with_feathered_edges_and_unit_plateau() {
        let rect = Rect::from_xywh(60, 12, 120, 24);
        let scrim = ScrimSpec {
            rgb: [3, 6, 11],
            alpha: 0.62,
            pad_epx: 4.0,
            feather_epx: 10.0,
        };
        let mesh = scrim_mesh(96, rect, scrim, 1.0, 1.0);
        assert_eq!(mesh.len(), SCRIM_TRIANGLES);
        assert_eq!(mesh.len(), 128);
        let mut min_x = f32::MAX;
        let mut max_x = f32::MIN;
        let mut min_y = f32::MAX;
        let mut max_y = f32::MIN;
        for (a, b, c, cols) in &mesh {
            for p in [a, b, c] {
                min_x = min_x.min(p.0);
                max_x = max_x.max(p.0);
                min_y = min_y.min(p.1);
                max_y = max_y.max(p.1);
            }
            for col in cols {
                assert!(col.iter().all(|v| (0.0..=1.0).contains(v)), "col={col:?}");
                // 预乘：rgb 各通道 ≤ alpha；α=0 时 rgb 必须为 0。
                for ch in &col[..3] {
                    assert!(*ch <= col[3] + 1e-6, "非预乘顶点色 {col:?}");
                }
            }
        }
        // 外框 = rect 外扩 pad(4) + feather(10)。
        assert!((min_x - 46.0).abs() < 1e-4, "min_x={min_x}");
        assert!((max_x - 194.0).abs() < 1e-4, "max_x={max_x}");
        assert!((min_y + 2.0).abs() < 1e-4, "min_y={min_y}");
        assert!((max_y - 50.0).abs() < 1e-4, "max_y={max_y}");
        // 平台区 = 原 rect 外扩 pad：中心与角部都被完整覆盖。
        for (x, y) in [(60.0, 24.0), (64.0, 16.0), (180.0, 36.0)] {
            assert!((alpha_at(&mesh, x, y) - 0.62).abs() < 1e-4, "平台 ({x},{y}) 应满罩");
        }
        // 羽化带中点：smoothstep(0.5)=0.5；外缘为 0。
        assert!((alpha_at(&mesh, 51.0, 24.0) - 0.31).abs() < 1e-4);
        assert!(alpha_at(&mesh, 46.0, 24.0) < 1e-4);
        assert!(alpha_at(&mesh, 60.0, -2.0) < 1e-4);
        // weight × platform_alpha 乘到所有顶点上。
        let weighted = scrim_mesh(96, rect, scrim, 0.5, 0.5);
        assert!((alpha_at(&weighted, 60.0, 24.0) - 0.62 * 0.25).abs() < 1e-4);
        // 预乘色相保持不变：暗罩顶点 RGB/R = (3,6,11)。
        let plateau = vertex_at(&mesh, 120.0, 24.0);
        let a = plateau[3];
        assert!((plateau[0] - a * 3.0 / 255.0).abs() < 1e-5);
        assert!((plateau[1] - a * 6.0 / 255.0).abs() < 1e-5);
        assert!((plateau[2] - a * 11.0 / 255.0).abs() < 1e-5);
    }

    #[test]
    fn scrim_alpha_zero_means_no_vertices() {
        let rect = Rect::from_xywh(60, 12, 120, 24);
        let visible = ScrimSpec {
            rgb: [3, 6, 11],
            alpha: 0.62,
            pad_epx: 4.0,
            feather_epx: 10.0,
        };
        let zero = ScrimSpec { alpha: 0.0, ..visible };
        assert!(scrim_mesh(96, rect, zero, 1.0, 1.0).is_empty());
        let mut scene = Scene::new(480, 48);
        draw_lyric_scrim_dpi(&mut scene, 96, rect, zero, 1.0, 1.0);
        assert!(scene.vertices.is_empty());
        // 权重为 0 或在面积退化的槽位也不产生顶点。
        assert!(scrim_mesh(96, rect, visible, 0.0, 1.0).is_empty());
        assert!(scrim_mesh(96, Rect::ZERO, visible, 1.0, 1.0).is_empty());
    }

    // ── hover 时间：格式 / 颜色 / 位置 ─────────────────────────────────────

    #[test]
    fn hover_time_format_matches_spec() {
        assert_eq!(
            format_hover_time(dur(83.0), dur(245.0)).as_deref(),
            Some("01:23 / 04:05")
        );
        assert_eq!(format_hover_time(dur(0.0), dur(59.0)).as_deref(), Some("00:00 / 00:59"));
        assert_eq!(format_hover_time(dur(5.9), dur(59.9)).as_deref(), Some("00:05 / 00:59"));
        // 超过总长 → 夹到总长。
        assert_eq!(
            format_hover_time(dur(999.0), dur(245.0)).as_deref(),
            Some("04:05 / 04:05")
        );
        // 未知时长 → 不显示。
        assert_eq!(format_hover_time(dur(12.0), Duration::ZERO), None);
        assert_eq!(format_hover_time(Duration::ZERO, Duration::ZERO), None);
    }

    #[test]
    fn hover_time_format_switches_to_hours_at_one_hour() {
        // 59:59 仍是 mm:ss；1 小时整起 h:mm:ss（时位不补零）。
        assert_eq!(
            format_hover_time(dur(3599.0), dur(3599.0)).as_deref(),
            Some("59:59 / 59:59")
        );
        assert_eq!(
            format_hover_time(dur(0.0), dur(3600.0)).as_deref(),
            Some("0:00:00 / 1:00:00")
        );
        assert_eq!(
            format_hover_time(dur(3661.0), dur(3725.0)).as_deref(),
            Some("1:01:01 / 1:02:05")
        );
        assert_eq!(
            format_hover_time(dur(36000.0), dur(36000.0)).as_deref(),
            Some("10:00:00 / 10:00:00")
        );
    }

    #[test]
    fn hover_time_colors_match_spec() {
        use MediaBarScene::*;
        assert_eq!(
            hover_time_color(Stillwater, true, false),
            Rgba8::rgba(255, 255, 255, 199)
        );
        assert_eq!(hover_time_color(Stillwater, false, false), Rgba8::rgba(15, 22, 32, 158));
        // 高对比：深 → #FFF，浅 → #000。
        assert_eq!(hover_time_color(Stillwater, true, true), Rgba8::rgb(255, 255, 255));
        assert_eq!(hover_time_color(Stillwater, false, true), Rgba8::rgb(0, 0, 0));
    }

    #[test]
    fn hover_time_layout_is_right_aligned_to_474_and_centered_at_24() {
        use MediaBarScene::*;
        // 静水 @96dpi：右对齐 474、字号 11、墨迹中心 24 → 顶 19、高 11。
        let (rect, font) = hover_time_layout(96, Stillwater);
        assert_eq!(font, 11.0);
        assert_eq!(rect.x + rect.w, 474);
        assert_eq!(rect.y, 19);
        assert_eq!(rect.h, 11);
        // 字号 11 为奇数、行顶取整到 19：行盒几何中心落在 24.5，但墨迹相对行顶
        // +0..font_px−1 ⇒ 墨迹中心 = 19 + (11−1)/2 = 24.0，正好压在 24 Epx 中线上。
        assert_eq!((rect.y as f32 + (font - 1.0) / 2.0), 24.0);
        assert!(((rect.y as f32 + rect.h as f32 / 2.0) - 24.0).abs() <= 0.5);
        // 高 DPI 等比缩放。
        let (rect, font) = hover_time_layout(144, Stillwater);
        assert_eq!(rect.x + rect.w, px_from_epx(474, 144));
        assert_eq!(font, px_from_epx(11, 144) as f32);
        assert_eq!(rect.x + rect.w, 711);
        assert_eq!(rect.h, 17);
        // 中心仍在 24 Epx（= 36 px @144dpi）。
        assert!((rect.y as f32 + rect.h as f32 / 2.0 - px_from_epx(24, 144) as f32).abs() <= 0.5);
    }

    #[test]
    fn hover_time_rect_is_oriented_for_vertical_taskbars() {
        use MediaBarScene::Stillwater;
        // 横排设计坐标（480×48）：x=314..474、y=19..30。
        let (logical, _) = hover_time_layout(96, Stillwater);
        assert_eq!((logical.x, logical.y, logical.w, logical.h), (314, 19, 160, 11));

        // 左侧竖排（rotation_deg = 90，最终场景 48×480）：必须换算成旋转层要的最终坐标。
        // 批次 12 前这里原样传横排坐标 → unrotate_rect 得 (19, −426, 11, 160) 越界 → 不画。
        let left = orient_hover_time_rect(logical, 90, 48, 480);
        assert_eq!((left.x, left.y, left.w, left.h), (18, 314, 11, 160));
        // 逆变换（text.rs::unrotate_rect 的 90° 公式）必须还原成原横排矩形。
        let back = Rect::from_xywh(left.y, 48 - (left.x + left.w), left.h, left.w);
        assert_eq!((back.x, back.y, back.w, back.h), (314, 19, 160, 11));
        // 右对齐 474 落在屏幕 y 尾端（314+160=474），x 18..29 围绕厚度中心 24。
        assert_eq!(left.y + left.h, 474);
        assert_eq!(left.x, 18);
        assert_eq!(left.x + left.w, 29);

        // 右侧竖排（rotation_deg = −90）：靠屏幕 y 首端（6..166），交叉轴仍居中。
        let right = orient_hover_time_rect(logical, -90, 48, 480);
        assert_eq!((right.x, right.y, right.w, right.h), (19, 6, 11, 160));
        let back = Rect::from_xywh(480 - (right.y + right.h), right.x, right.h, right.w);
        assert_eq!((back.x, back.y, back.w, back.h), (314, 19, 160, 11));

        // 横排（rotation_deg = 0）：原样使用。
        let bottom = orient_hover_time_rect(logical, 0, 480, 48);
        assert_eq!((bottom.x, bottom.y, bottom.w, bottom.h), (314, 19, 160, 11));
    }

    #[test]
    fn hover_band_expands_from_16_to_84_with_alpha() {
        assert_eq!(hover_band_epx(0.0), 16.0);
        assert_eq!(hover_band_epx(1.0), 84.0);
        assert_eq!(hover_band_epx(0.5), 50.0);
        assert_eq!(hover_band_epx(-1.0), 16.0);
        assert_eq!(hover_band_epx(2.0), 84.0);
    }

    // ── hover 时间状态机 ───────────────────────────────────────────────────

    /// 以 20 Hz（50 ms 一帧）推进到 `t_ms`，返回每帧 changed 的汇总。
    // 10 个参数是「状态机 + 时钟 + 推进区间 + 一帧的全部输入」的测试直传；
    // 拆结构体反而让每个调用点更啰嗦。
    #[allow(clippy::too_many_arguments)]
    fn advance(
        st: &mut HoverTimeState,
        t0: Instant,
        from_ms: &mut u64,
        to_ms: u64,
        enabled: bool,
        hovered: bool,
        reduced: bool,
        position: Duration,
        duration: Duration,
        tr: &TrackIdentity,
    ) -> bool {
        let mut any = false;
        while *from_ms < to_ms {
            *from_ms = (*from_ms + 50).min(to_ms);
            any |= st.update(
                t0 + Duration::from_millis(*from_ms),
                input(enabled, hovered, reduced, position, duration, tr),
            );
        }
        any
    }

    #[test]
    fn hover_time_dwells_400ms_then_fades_in_160ms() {
        let t0 = Instant::now();
        let tr = track("A");
        let mut st = HoverTimeState::default();
        let mut t = 0u64;
        // 进入 hover（t=0）：不显示、忙（等 dwell）。
        assert!(st.update(t0, input(true, true, false, dur(83.0), dur(245.0), &tr)));
        assert!(st.busy());
        assert_eq!(st.text(), None);
        assert_eq!(st.alpha(), 0.0);

        // t=350ms：仍未揭示、仍不显示。
        advance(&mut st, t0, &mut t, 350, true, true, false, dur(83.0), dur(245.0), &tr);
        assert!(!st.is_revealed());
        assert_eq!(st.text(), None);
        assert_eq!(st.alpha(), 0.0);
        assert!(st.busy(), "等 dwell 期间必须保持忙");

        // t=400ms：刚满 400 → 揭示；alpha 从 0 开始淡入。
        advance(&mut st, t0, &mut t, 400, true, true, false, dur(83.0), dur(245.0), &tr);
        assert!(st.is_revealed());
        assert_eq!(st.text(), Some("01:23 / 04:05"));
        assert!(st.alpha() > 0.0 && st.alpha() < 1.0, "alpha={}", st.alpha());
        assert!(st.busy(), "淡入未满必须保持忙");

        // 再过 150ms（t=550）：160ms 淡入完成 → alpha=1、不再忙。
        advance(&mut st, t0, &mut t, 550, true, true, false, dur(83.0), dur(245.0), &tr);
        assert_eq!(st.alpha(), 1.0);
        assert!(!st.busy(), "完全显示后不忙（不 30Hz 重绘）");
        assert_eq!(st.text(), Some("01:23 / 04:05"));
    }

    #[test]
    fn hover_time_short_pass_under_400ms_never_shows() {
        let t0 = Instant::now();
        let tr = track("A");
        let mut st = HoverTimeState::default();
        let mut t = 0u64;
        st.update(t0, input(true, true, false, dur(10.0), dur(200.0), &tr));
        advance(&mut st, t0, &mut t, 350, true, true, false, dur(10.0), dur(200.0), &tr);
        // 350ms 移出（< 400）。
        advance(&mut st, t0, &mut t, 500, true, false, false, dur(10.0), dur(200.0), &tr);
        assert_eq!(st.text(), None);
        assert_eq!(st.alpha(), 0.0);
        assert!(!st.is_revealed());
        assert!(!st.busy());
        // 再次进入要重新计满 400ms（计时清零）。
        let mut t2 = 500u64;
        advance(&mut st, t0, &mut t2, 800, true, true, false, dur(10.0), dur(200.0), &tr);
        assert_eq!(st.text(), None, "重新 hover 后 300ms 不应显示");
        advance(&mut st, t0, &mut t2, 950, true, true, false, dur(10.0), dur(200.0), &tr);
        assert!(st.is_revealed());
        assert!(st.text().is_some());
    }

    #[test]
    fn hover_time_fades_out_200ms_from_current_opacity_and_can_be_interrupted() {
        let t0 = Instant::now();
        let tr = track("A");
        let mut st = HoverTimeState::default();
        let mut t = 0u64;
        advance(&mut st, t0, &mut t, 600, true, true, false, dur(83.0), dur(245.0), &tr);
        assert_eq!(st.alpha(), 1.0);
        assert_eq!(st.text(), Some("01:23 / 04:05"));

        // 移出：100ms 后应从 1.0 淡到约 0.5（从当前值出发）。
        advance(&mut st, t0, &mut t, 700, true, false, false, dur(83.0), dur(245.0), &tr);
        let mid = st.alpha();
        assert!(mid > 0.4 && mid < 0.6, "mid alpha={mid}");
        assert_eq!(st.text(), Some("01:23 / 04:05"), "淡出期间保留文字");
        assert!(st.busy());

        // 淡出途中再次 hover → 立即从当前 opacity 淡入（不重新 dwell）。
        assert!(st.update(
            t0 + Duration::from_millis(700),
            input(true, true, false, dur(83.0), dur(245.0), &tr)
        ));
        assert!(st.is_revealed(), "淡出被打断时不应重新等 400ms");
        let before = st.alpha();
        advance(&mut st, t0, &mut t, 750, true, true, false, dur(83.0), dur(245.0), &tr);
        assert!(st.alpha() > before, "应继续淡入 {} → {}", before, st.alpha());
        assert!(st.text().is_some());

        // 再移出并走完 200ms → alpha=0、文字清空、不忙。
        advance(&mut st, t0, &mut t, 800, true, false, false, dur(83.0), dur(245.0), &tr);
        assert!(st.alpha() > 0.0);
        advance(
            &mut st,
            t0,
            &mut t,
            1100,
            true,
            false,
            false,
            dur(83.0),
            dur(245.0),
            &tr,
        );
        assert_eq!(st.alpha(), 0.0);
        assert_eq!(st.text(), None);
        assert!(!st.busy());
    }

    #[test]
    fn hover_time_disabled_or_unknown_duration_shows_nothing() {
        let t0 = Instant::now();
        let tr = track("A");
        // 开关关：hover 很久也不显示、不忙。
        let mut st = HoverTimeState::default();
        let mut t = 0u64;
        advance(
            &mut st,
            t0,
            &mut t,
            2000,
            false,
            true,
            false,
            dur(83.0),
            dur(245.0),
            &tr,
        );
        assert_eq!(st.text(), None);
        assert_eq!(st.alpha(), 0.0);
        assert!(!st.busy());

        // 时长未知：不显示。
        let mut st = HoverTimeState::default();
        let mut t = 0u64;
        advance(
            &mut st,
            t0,
            &mut t,
            2000,
            true,
            true,
            false,
            dur(83.0),
            Duration::ZERO,
            &tr,
        );
        assert_eq!(st.text(), None);
        assert_eq!(st.alpha(), 0.0);
        assert!(!st.busy());

        // 显示途中关掉开关 → 立即清空。
        let mut st = HoverTimeState::default();
        let mut t = 0u64;
        advance(&mut st, t0, &mut t, 700, true, true, false, dur(83.0), dur(245.0), &tr);
        assert_eq!(st.alpha(), 1.0);
        assert!(st.update(
            t0 + Duration::from_millis(700),
            input(false, true, false, dur(83.0), dur(245.0), &tr)
        ));
        assert_eq!(st.text(), None);
        assert_eq!(st.alpha(), 0.0);
        assert!(!st.busy());
    }

    #[test]
    fn hover_time_text_updates_on_second_change_and_seek_immediately() {
        let t0 = Instant::now();
        let tr = track("A");
        let mut st = HoverTimeState::default();
        let mut t = 0u64;
        advance(&mut st, t0, &mut t, 600, true, true, false, dur(83.2), dur(245.0), &tr);
        assert_eq!(st.text(), Some("01:23 / 04:05"));

        // 同一秒内位置推进（83.9s）→ 文字不变、update 不报变化。
        let changed = st.update(
            t0 + Duration::from_millis(600),
            input(true, true, false, dur(83.9), dur(245.0), &tr),
        );
        assert!(!changed, "秒未变不应触发重绘");
        assert_eq!(st.text(), Some("01:23 / 04:05"));

        // 跨到下一秒 → 文字更新。
        let changed = st.update(
            t0 + Duration::from_millis(650),
            input(true, true, false, dur(84.0), dur(245.0), &tr),
        );
        assert!(changed);
        assert_eq!(st.text(), Some("01:24 / 04:05"));

        // 暂停（position 冻结）→ 文字不动。
        let changed = st.update(
            t0 + Duration::from_millis(700),
            input(true, true, false, dur(84.0), dur(245.0), &tr),
        );
        assert!(!changed);

        // seek 到 2:00 → 立即反映。
        let changed = st.update(
            t0 + Duration::from_millis(750),
            input(true, true, false, dur(120.0), dur(245.0), &tr),
        );
        assert!(changed);
        assert_eq!(st.text(), Some("02:00 / 04:05"));
    }

    #[test]
    fn hover_time_resets_on_track_change_and_redwells() {
        let t0 = Instant::now();
        let a = track("A");
        let b = track("B");
        let mut st = HoverTimeState::default();
        let mut t = 0u64;
        advance(&mut st, t0, &mut t, 700, true, true, false, dur(83.0), dur(245.0), &a);
        assert_eq!(st.text(), Some("01:23 / 04:05"));
        assert_eq!(st.alpha(), 1.0);

        // 切歌（仍 hover）→ 立即清空，重新 dwell 400ms。
        let changed = st.update(
            t0 + Duration::from_millis(700),
            input(true, true, false, Duration::ZERO, dur(180.0), &b),
        );
        assert!(changed);
        assert_eq!(st.text(), None);
        assert_eq!(st.alpha(), 0.0);
        assert!(!st.is_revealed());
        advance(&mut st, t0, &mut t, 1050, true, true, false, dur(3.0), dur(180.0), &b);
        assert_eq!(st.text(), None, "切歌后不足 400ms 不应显示");
        advance(&mut st, t0, &mut t, 1300, true, true, false, dur(4.0), dur(180.0), &b);
        assert_eq!(st.text(), Some("00:04 / 03:00"), "新曲目时间");
    }

    #[test]
    fn hover_time_reduced_motion_shows_and_hides_instantly() {
        let t0 = Instant::now();
        let tr = track("A");
        let mut st = HoverTimeState::default();
        // 400ms 前不显示。
        let mut t = 0u64;
        st.update(t0, input(true, true, true, dur(83.0), dur(245.0), &tr));
        advance(&mut st, t0, &mut t, 350, true, true, true, dur(83.0), dur(245.0), &tr);
        assert_eq!(st.alpha(), 0.0);
        assert_eq!(st.text(), None);
        // 满 400ms 的同一帧：alpha 直接 1.0（无淡入）。
        advance(&mut st, t0, &mut t, 400, true, true, true, dur(83.0), dur(245.0), &tr);
        assert_eq!(st.alpha(), 1.0);
        assert_eq!(st.text(), Some("01:23 / 04:05"));
        assert!(!st.busy());
        // 移出：直接隐藏（无淡出、无残留文字）。
        advance(&mut st, t0, &mut t, 450, true, false, true, dur(83.0), dur(245.0), &tr);
        assert_eq!(st.alpha(), 0.0);
        assert_eq!(st.text(), None);
        assert!(!st.busy());
    }

    #[test]
    fn hover_time_survives_tiny_dt_and_stays_bounded() {
        // 一帧 dt 很大（掉帧/唤醒迟到）不能把 alpha 推过 1；last_frame 初值不跳变。
        let t0 = Instant::now();
        let tr = track("A");
        let mut st = HoverTimeState::default();
        st.update(t0, input(true, true, false, dur(1.0), dur(10.0), &tr));
        st.update(
            t0 + Duration::from_millis(400),
            input(true, true, false, dur(1.0), dur(10.0), &tr),
        );
        assert!(st.is_revealed());
        st.update(
            t0 + Duration::from_secs(10),
            input(true, true, false, dur(1.0), dur(10.0), &tr),
        );
        assert_eq!(st.alpha(), 1.0);
        assert!(st.alpha().is_finite());
    }

    #[test]
    fn hover_time_reset_clears_everything() {
        let t0 = Instant::now();
        let tr = track("A");
        let mut st = HoverTimeState::default();
        let mut t = 0u64;
        advance(&mut st, t0, &mut t, 700, true, true, false, dur(83.0), dur(245.0), &tr);
        assert!(st.alpha() > 0.0);
        st.reset();
        assert_eq!(st.alpha(), 0.0);
        assert_eq!(st.text(), None);
        assert!(!st.busy());
        assert!(!st.is_hovering());
        assert!(!st.is_revealed());
    }

    // ── 无歌词兜底 / 纯音乐 ────────────────────────────────────────────────

    #[test]
    fn fallback_lines_use_title_and_artist() {
        assert_eq!(
            fallback_lines("夜曲", "周杰伦"),
            ("夜曲".to_string(), Some("周杰伦".to_string()))
        );
        assert_eq!(
            fallback_lines("  夜曲  ", "  周杰伦 "),
            ("夜曲".to_string(), Some("周杰伦".to_string()))
        );
        // 标题缺失 → 未知歌曲；歌手缺失 → 只显示一行。
        assert_eq!(
            fallback_lines("", "周杰伦"),
            ("未知歌曲".to_string(), Some("周杰伦".to_string()))
        );
        assert_eq!(
            fallback_lines("   ", "周杰伦"),
            ("未知歌曲".to_string(), Some("周杰伦".to_string()))
        );
        assert_eq!(fallback_lines("夜曲", "  "), ("夜曲".to_string(), None));
        assert_eq!(fallback_lines("", ""), ("未知歌曲".to_string(), None));
    }

    #[test]
    fn instrumental_prompt_only_lines_are_detected() {
        assert!(lines_are_instrumental(["纯音乐，请欣赏"]));
        assert!(lines_are_instrumental(["", "纯音乐，请欣赏", "  "]));
        assert!(lines_are_instrumental(["纯音乐，请欣赏。"]));
        assert!(lines_are_instrumental(["此歌曲为没有填词的纯音乐，请您欣赏"]));
        // 有真正歌词 → 不是纯音乐。
        assert!(!lines_are_instrumental(["纯音乐，请欣赏", "爱你孤身走暗巷"]));
        assert!(!lines_are_instrumental(["晴天"]));
        // 全空 / 空列表 → 是「无歌词」不是「纯音乐」。
        assert!(!lines_are_instrumental(["", "  "]));
        assert!(!lines_are_instrumental(std::iter::empty::<&str>()));
    }

    #[test]
    fn instrumental_line_constant_is_centered_text() {
        assert_eq!(INSTRUMENTAL_LINE, "♪ 纯音乐");
        assert_eq!(UNKNOWN_TITLE, "未知歌曲");
    }
}
