// SPDX-License-Identifier: GPL-3.0-only
//! 批次 5：任务栏磨砂背景的纯函数层。
//!
//! 这里只做「给定参数 → 字节」的确定性计算，不碰任何 Win32 / GPU / 文件 IO：
//!
//! - 配置项如何映射成可见性、透明度与底色（[`background_visible`]、
//!   [`background_base_alpha`]、[`background_texture_alpha`]、[`backdrop_tint`]）；
//! - 深浅主题双向翻转的迟滞闸门 [`ToneGate`]（180 ms 去抖，与 [`THEME_DEBOUNCE_MS`] 同窗）；
//! - 封面 → 小网格 → 盒式模糊 → 双线性放大的「磨砂纹理」（[`blur_cover_texture`]）；
//! - [`bake_backdrop`]：整帧 **预乘 RGBA** 背景位图（铺满整个 host、羽化边、纹理层、底色层、1px 边框）。
//!
//! 输出字节布局固定为 `R, G, B, A`（每像素 4 字节，行优先、无行填充），与
//! `meowody_render` 的 `Rgba8` 同构。**预乘**指 `rgb ≤ a`，上屏时按预乘 alpha 混合
//! （普通 `SrcOver` 的 `SRC_ALPHA` 混合会把预乘图再乘一次 alpha，接的时候要选
//! `ONE / INV_SRC_ALPHA` 或先反预乘——见 [`bake_backdrop`] 的文档）。

use crate::appearance::{MotionTier, Rgba, THEME_DEBOUNCE_MS, scrim_fade_frames_for};
use crate::config::{BackgroundMaterial, BackgroundStyle};

/// 背景淡入 / 淡出帧数（[`MotionTier::Full`] 下；20 Hz 主循环 ≈ 400 ms）。
pub const BG_FADE_FRAMES: u32 = 8;
/// [`BG_FADE_FRAMES`] 的别名（上层接线用的「背景」命名习惯）。
pub const BACKDROP_FADE_FRAMES: u32 = BG_FADE_FRAMES;
/// 背景面板相对窗口四边的内缩（Epx）。
///
/// 2026-12-19 用户反馈「背景没把整个 host 覆盖完全」：磨砂必须**铺满整个 host**，
/// 所以默认内缩为 0（此前是 4 Epx，四周会露出一圈任务栏底色）。
pub const BG_PANEL_INSET_EPX: i32 = 0;
/// 背景面板圆角半径（Epx）。
///
/// 与 [`BG_PANEL_INSET_EPX`] 同理：铺满 host 时圆角会在四个角露出任务栏底色，默认 0（直角贴边）。
pub const BG_PANEL_RADIUS_EPX: i32 = 0;
/// 面板边缘羽化宽度（px；1.5 = 一个半物理像素的软过渡）。
pub const BG_EDGE_FEATHER_PX: f32 = 1.5;
/// 底色层在浓度 100% 时的最大 alpha。
pub const BG_BASE_MAX_ALPHA: u8 = 150;
/// 封面模糊纹理层在「浓度 100% × 纹理透明度 100%」时的最大 alpha。
pub const BG_TEXTURE_MAX_ALPHA: u8 = 200;
/// 深色主题下边框的 alpha 上限（白线）。
pub const BG_BORDER_ALPHA_DARK: u8 = 34;
/// 浅色主题下边框的 alpha 上限（近黑线）。
pub const BG_BORDER_ALPHA_LIGHT: u8 = 28;

/// 深浅主题翻转的迟滞窗口（ms）：与主题事件去抖同窗（[`THEME_DEBOUNCE_MS`] = 180）。
pub const TONE_GATE_HOLD_MS: u64 = THEME_DEBOUNCE_MS;
/// [`TONE_GATE_HOLD_MS`] 的别名（上层接线用的「迟滞」命名习惯）。
pub const TONE_HYSTERESIS_MS: u64 = TONE_GATE_HOLD_MS;

/// 强调色有效判定：`max(r, g, b)` 的下限。低于它算「近黑」，拿来做色调只会得到脏暗块。
pub const ACCENT_MIN_MAX_CHANNEL: u8 = 24;
/// 强调色有效判定：`max − min` 的下限。低于它算「近灰」，没有色相可用。
pub const ACCENT_MIN_CHROMA: u8 = 12;

/// 封面色在深色中性底上的混入比例（30%）。
pub const COVER_DARK_ACCENT_MIX: f32 = 0.30;
/// 封面色在浅色中性底上的混入比例（22%）。
pub const COVER_LIGHT_ACCENT_MIX: f32 = 0.22;

/// 整帧背景的像素数上限（16M = 16 × 1024 × 1024）：超过视为调用方传错尺寸，直接返回空。
pub const MAX_BACKDROP_PIXELS: u64 = 16 * 1024 * 1024;

/// 磨砂纹理的模糊网格长边（格）。
const BLUR_GRID_MAX_SIDE: u32 = 24;
/// 磨砂纹理的模糊网格短边下限（格）。
const BLUR_GRID_MIN_SIDE: u32 = 4;
/// 每格降采样时每轴取的样本数（3 × 3 分层采样）。
const BLUR_CELL_SAMPLES: u32 = 3;
/// 盒式模糊半径（格）。
const BLUR_RADIUS: i32 = 2;
/// 盒式模糊遍数（可分离：每遍先横后竖）。
const BLUR_PASSES: usize = 3;

// ---------------------------------------------------------------------------
// 可见性 / 帧数 / 透明度
// ---------------------------------------------------------------------------

/// 背景此刻是否应该可见。
///
/// 只有磨砂材质才画背景（透明材质 = 完全沿用既有无背景观感）；磨砂下「正在放媒体」
/// 或用户勾了「空闲时保留」（`keep_when_idle`）二者满足其一即可见。
pub fn background_visible(material: BackgroundMaterial, has_media: bool, keep_when_idle: bool) -> bool {
    material == BackgroundMaterial::Frosted && (has_media || keep_when_idle)
}

/// 背景淡入 / 淡出在给定动效档位下的有效帧数。
///
/// 语义与暂停遮罩 [`scrim_fade_frames_for`] 一致：背景是**状态信息**不是纯装饰，
/// 所以 [`MotionTier::Reduced`] / [`MotionTier::Instant`] 仍保留 `min(base, 1)` 帧
/// （`base == 0` 时当然是 0）——让状态仍然更新，只是不做渐变过程；
/// [`MotionTier::Full`] 原样返回 `base`。
pub fn background_fade_frames_for(tier: MotionTier, base: u32) -> u32 {
    scrim_fade_frames_for(tier, base)
}

/// [`background_fade_frames_for`] 的简写：固定用 [`BG_FADE_FRAMES`] 作为 `base`
/// （`Full → 8`，`Reduced / Instant → 1`）。
pub fn backdrop_fade_frames_for(tier: MotionTier) -> u32 {
    background_fade_frames_for(tier, BG_FADE_FRAMES)
}

/// 底色层 alpha：`strength_percent` 夹到 `0..=100` 后线性映射到 `0..=BG_BASE_MAX_ALPHA`。
///
/// `0 → 0`、`100 → 150`（向下取整，保证不越过上限）。
pub fn background_base_alpha(strength_percent: u8) -> u8 {
    let strength = strength_percent.min(100) as u32;
    (BG_BASE_MAX_ALPHA as u32 * strength / 100) as u8
}

/// 封面模糊纹理层 alpha：`BG_TEXTURE_MAX_ALPHA × 浓度 × 纹理透明度 / 10000`。
///
/// 两个入参各自夹到 `0..=100`；任一为 0 则 0，`100 / 100 → 200`。
pub fn background_texture_alpha(strength_percent: u8, texture_opacity_percent: u8) -> u8 {
    let strength = strength_percent.min(100) as u32;
    let opacity = texture_opacity_percent.min(100) as u32;
    (BG_TEXTURE_MAX_ALPHA as u32 * strength * opacity / 10_000) as u8
}

// ---------------------------------------------------------------------------
// 强调色 / 底色 / 边框
// ---------------------------------------------------------------------------

/// 强调色（封面色）是否有效。
///
/// 从封面上自动取的「主色」经常是近黑（暗部背景）或近灰（黑白/灰阶图），拿去做色调
/// 只会得到一团脏色。判定用两个阈值：
///
/// - `max(r, g, b) >= 24`（否则算近黑，没有抬色能力）；
/// - `max − min >= 12`（否则算近灰，没有色相）。
///
/// 两条都满足才算有效；无效时 [`backdrop_tint`] 的封面色回落中性。
pub fn accent_is_valid(accent: [u8; 3]) -> bool {
    let max = accent[0].max(accent[1]).max(accent[2]);
    let min = accent[0].min(accent[1]).min(accent[2]);
    max >= ACCENT_MIN_MAX_CHANNEL && max - min >= ACCENT_MIN_CHROMA
}

/// 深色主题下三档风格的中性 / 冷 / 暖底色（不透明）。
const DARK_NEUTRAL: [u8; 3] = [0x1E, 0x22, 0x28]; // #1E2228
const DARK_COOL: [u8; 3] = [0x16, 0x26, 0x3A]; // #16263A
const DARK_WARM: [u8; 3] = [0x33, 0x26, 0x1C]; // #33261C
/// 浅色主题下三档风格的中性 / 冷 / 暖底色（不透明）。
const LIGHT_NEUTRAL: [u8; 3] = [0xF2, 0xF3, 0xF5]; // #F2F3F5
const LIGHT_COOL: [u8; 3] = [0xE4, 0xED, 0xF6]; // #E4EDF6
const LIGHT_WARM: [u8; 3] = [0xF7, 0xEF, 0xE4]; // #F7EFE4

/// 底色层的**不透明**风格化底色（`alpha` 恒为 255；最终透明度由
/// [`background_base_alpha`] 决定）。
///
/// | 风格 | 深色 | 浅色 |
/// |---|---|---|
/// | 中性 | `#1E2228` | `#F2F3F5` |
/// | 冷色 | `#16263A` | `#E4EDF6` |
/// | 暖色 | `#33261C` | `#F7EFE4` |
/// | 封面色 | 中性底混入 30% 强调色 | 中性底混入 22% 强调色 |
///
/// 深色底都压在相对亮度 ≤ 0.03（白字对比 ≥ 14:1）；即使封面色取到最亮的有效强调色，
/// 30% 的混入仍把白字对比留在 5:1 以上。浅色底反之保持高亮度，深色前景仍有充足对比。
///
/// [`BackgroundStyle::Invalid`]、或封面色但 `accent` 为 `None` / 无效时，一律等同中性。
/// 纯函数：不 panic、不产生 NaN，alpha 永远是 255。
pub fn backdrop_tint(style: BackgroundStyle, accent: Option<[u8; 3]>, dark: bool) -> Rgba {
    let (neutral, cool, warm) = if dark {
        (DARK_NEUTRAL, DARK_COOL, DARK_WARM)
    } else {
        (LIGHT_NEUTRAL, LIGHT_COOL, LIGHT_WARM)
    };
    let opaque = |c: [u8; 3]| Rgba::rgb(c[0], c[1], c[2]);
    match style.effective() {
        BackgroundStyle::Neutral => opaque(neutral),
        BackgroundStyle::Cool => opaque(cool),
        BackgroundStyle::Warm => opaque(warm),
        BackgroundStyle::Cover => match accent {
            Some(a) if accent_is_valid(a) => {
                let mix = if dark {
                    COVER_DARK_ACCENT_MIX
                } else {
                    COVER_LIGHT_ACCENT_MIX
                };
                opaque(neutral).mix(Rgba::rgb(a[0], a[1], a[2]), mix).with_alpha(255)
            }
            // 没有强调色 / 强调色无效：回落中性。
            _ => opaque(neutral),
        },
        // `effective()` 已把 Invalid 映射成 Neutral；这里只是穷尽匹配的兜底。
        BackgroundStyle::Invalid => opaque(neutral),
    }
}

/// 边框颜色：深色主题是白线（alpha = [`BG_BORDER_ALPHA_DARK`]），
/// 浅色主题是近黑线（alpha = [`BG_BORDER_ALPHA_LIGHT`]）。
///
/// 返回的 alpha 是**上限**；[`bake_backdrop`] 会再按背景浓度缩放
/// （浓度 0 → 边框 alpha 0）。
pub fn backdrop_border(dark: bool) -> Rgba {
    if dark {
        Rgba::new(255, 255, 255, BG_BORDER_ALPHA_DARK)
    } else {
        Rgba::new(0, 0, 0, BG_BORDER_ALPHA_LIGHT)
    }
}

// ---------------------------------------------------------------------------
// ToneGate：深浅主题双向翻转的迟滞闸门
// ---------------------------------------------------------------------------

/// 深浅主题翻转的迟滞闸门（防抖 180 ms），防止取样抖动导致背景色调来回切。
///
/// 语义：
/// - `desired == committed`：清掉 pending，返回 `false`（方向没变）。
/// - `desired != committed`：第一次（或 pending 方向不同）时以 `now_ms` 为起点开始计时，
///   返回 `false`；同一 `desired` 持续到 `now_ms - pending_since >= TONE_GATE_HOLD_MS`
///   才提交（翻转 `committed`、清 pending、返回 `true`）。
/// - 中途 desired 闪回已提交值会清掉 pending，再次翻转必须**重新计满 180 ms**。
///
/// `update` 只在「已提交值真的翻转」的那一次返回 `true`——调用方据此决定是否
/// 重建背景色调（以及是否走淡入过渡）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ToneGate {
    committed_dark: bool,
    pending_dark: Option<bool>,
    pending_since_ms: u64,
}

impl ToneGate {
    /// 建一个已提交值为 `initial_dark` 的闸门（初始状态直接生效，不走 180 ms）。
    pub const fn new(initial_dark: bool) -> Self {
        Self {
            committed_dark: initial_dark,
            pending_dark: None,
            pending_since_ms: 0,
        }
    }

    /// 当前已提交（实际生效）的深浅值。
    pub const fn committed(&self) -> bool {
        self.committed_dark
    }

    /// 是否有一次翻转正在等待满 180 ms（pending 方向与已提交方向相反）。
    pub const fn pending(&self) -> bool {
        self.pending_dark.is_some()
    }

    /// 立刻设定已提交值并清掉正在等待的翻转（例如系统主题切换事件已由上层去抖确认）。
    pub fn reset(&mut self, dark: bool) {
        self.committed_dark = dark;
        self.pending_dark = None;
        self.pending_since_ms = 0;
    }

    /// 喂入当前观察到的 `desired_dark` 与时间戳（ms，单调时钟）。
    ///
    /// 只有「同一方向持续满 [`TONE_GATE_HOLD_MS`] 并真正提交翻转」的那一次返回 `true`。
    pub fn update(&mut self, desired_dark: bool, now_ms: u64) -> bool {
        if desired_dark == self.committed_dark {
            // 回到已提交方向：正在等待的翻转作废，必须从头计时。
            self.pending_dark = None;
            self.pending_since_ms = 0;
            return false;
        }
        match self.pending_dark {
            Some(pending) if pending == desired_dark => {}
            _ => {
                // 第一次出现，或 pending 方向变了：以现在为起点重新计时。
                self.pending_dark = Some(desired_dark);
                self.pending_since_ms = now_ms;
                return false;
            }
        }
        if now_ms.saturating_sub(self.pending_since_ms) >= TONE_GATE_HOLD_MS {
            self.committed_dark = desired_dark;
            self.pending_dark = None;
            self.pending_since_ms = 0;
            true
        } else {
            false
        }
    }
}

// ---------------------------------------------------------------------------
// blur_cover_texture：封面 → 磨砂纹理
// ---------------------------------------------------------------------------

/// 把封面模糊成一张 `out_w × out_h` 的不透明 RGB 图（`R, G, B, A=255` 直通色）。
///
/// 算法（便宜、确定性、任何输入都不 panic）：
/// 1. **cover-fit 居中裁剪**：按 `out_w : out_h` 的宽高比从封面中心裁一块最大矩形，
///    不拉伸变形；封面不够宽 / 不够高时裁另一维。
/// 2. **降采样**到小网格（长边 24 格、短边按比例且不小于 4 格）：每格 3×3 分层采样取平均。
/// 3. **可分离盒式模糊**：半径 2 格、3 遍（先横后竖，边界复制）——等效近似高斯，
///    把封面细节抹成柔和色块，但保留大的明暗 / 色彩走向。
/// 4. **双线性放大**到 `out_w × out_h`，alpha 恒为 255。
///
/// 下面这些情况返回**空 `Vec`**（调用方按「没有纹理层」处理）：
/// - `cw == 0 || ch == 0 || out_w == 0 || out_h == 0`；
/// - `cover.len() < cw * ch * 4`（切片长度不够）或尺寸乘法溢出；
/// - 输出像素数超过 [`MAX_BACKDROP_PIXELS`]（16M）。
pub fn blur_cover_texture(cover: &[u8], cw: u32, ch: u32, out_w: u32, out_h: u32) -> Vec<u8> {
    if cw == 0 || ch == 0 || out_w == 0 || out_h == 0 {
        return Vec::new();
    }
    let Some(need) = (cw as usize).checked_mul(ch as usize).and_then(|n| n.checked_mul(4)) else {
        return Vec::new();
    };
    if cover.len() < need {
        return Vec::new();
    }
    let Some(out_pixels) = (out_w as u64).checked_mul(out_h as u64) else {
        return Vec::new();
    };
    if out_pixels > MAX_BACKDROP_PIXELS {
        return Vec::new();
    }
    let Some(out_len) = usize::try_from(out_pixels).ok().and_then(|n| n.checked_mul(4)) else {
        return Vec::new();
    };

    let (gw, gh) = blur_grid_dims(out_w, out_h);

    // 1) 居中 cover-fit 裁剪：取输出宽高比的中心矩形。
    let cw_f = cw as f64;
    let ch_f = ch as f64;
    let out_aspect = out_w as f64 / out_h as f64;
    let (crop_w, crop_h) = if cw_f / ch_f > out_aspect {
        (ch_f * out_aspect, ch_f)
    } else {
        (cw_f, cw_f / out_aspect)
    };
    let crop_x = (cw_f - crop_w) / 2.0;
    let crop_y = (ch_f - crop_h) / 2.0;

    let mut grid = vec![[0.0f32; 3]; (gw * gh) as usize];
    let samples = BLUR_CELL_SAMPLES;
    let inv_n = 1.0 / (samples * samples) as f32;
    for gy in 0..gh {
        for gx in 0..gw {
            let mut sum = [0.0f32; 3];
            for sy in 0..samples {
                for sx in 0..samples {
                    // 格子内的分层采样点（中心化等分 3 份）。
                    let fx = (gx as f64 + (sx as f64 + 0.5) / samples as f64) / gw as f64;
                    let fy = (gy as f64 + (sy as f64 + 0.5) / samples as f64) / gh as f64;
                    let px = ((crop_x + fx * crop_w).floor() as i64).clamp(0, cw as i64 - 1) as u32;
                    let py = ((crop_y + fy * crop_h).floor() as i64).clamp(0, ch as i64 - 1) as u32;
                    let c = rgb_at(cover, cw, px, py);
                    sum[0] += c[0];
                    sum[1] += c[1];
                    sum[2] += c[2];
                }
            }
            grid[(gy * gw + gx) as usize] = [sum[0] * inv_n, sum[1] * inv_n, sum[2] * inv_n];
        }
    }

    // 2) 可分离盒式模糊：3 遍（先横后竖，边界复制）。
    let mut scratch = vec![[0.0f32; 3]; (gw * gh) as usize];
    for _ in 0..BLUR_PASSES {
        box_blur_horizontal(&grid, &mut scratch, gw, gh, BLUR_RADIUS);
        box_blur_vertical(&scratch, &mut grid, gw, gh, BLUR_RADIUS);
    }

    // 3) 双线性放大到 out_w×out_h（像素中心对齐），alpha 恒 255。
    let mut out = vec![0u8; out_len];
    let gw_usize = gw as usize;
    let gh_usize = gh as usize;
    let out_w_usize = out_w as usize;
    for y in 0..out_h {
        let fy = ((y as f64 + 0.5) * gh as f64 / out_h as f64 - 0.5).clamp(0.0, (gh - 1) as f64);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(gh_usize - 1);
        let ty = (fy - y0 as f64) as f32;
        for x in 0..out_w {
            let fx = ((x as f64 + 0.5) * gw as f64 / out_w as f64 - 0.5).clamp(0.0, (gw - 1) as f64);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(gw_usize - 1);
            let tx = (fx - x0 as f64) as f32;
            let p00 = grid[y0 * gw_usize + x0];
            let p10 = grid[y0 * gw_usize + x1];
            let p01 = grid[y1 * gw_usize + x0];
            let p11 = grid[y1 * gw_usize + x1];
            let lerp = |a: f32, b: f32| a + (b - a) * tx;
            let top = [lerp(p00[0], p10[0]), lerp(p00[1], p10[1]), lerp(p00[2], p10[2])];
            let bottom = [lerp(p01[0], p11[0]), lerp(p01[1], p11[1]), lerp(p01[2], p11[2])];
            let i = (y as usize * out_w_usize + x as usize) * 4;
            for c in 0..3 {
                let v = top[c] + (bottom[c] - top[c]) * ty;
                out[i + c] = v.round().clamp(0.0, 255.0) as u8;
            }
            out[i + 3] = 255;
        }
    }
    out
}

/// 模糊网格尺寸：长边 24 格，短边按输出宽高比缩放并夹在 `[4, 24]`。
fn blur_grid_dims(out_w: u32, out_h: u32) -> (u32, u32) {
    let max_side = BLUR_GRID_MAX_SIDE as f64;
    let min_side = BLUR_GRID_MIN_SIDE as f64;
    let (gw, gh) = if out_w >= out_h {
        let gh = (max_side * out_h as f64 / out_w as f64)
            .round()
            .clamp(min_side, max_side);
        (max_side, gh)
    } else {
        let gw = (max_side * out_w as f64 / out_h as f64)
            .round()
            .clamp(min_side, max_side);
        (gw, max_side)
    };
    (gw as u32, gh as u32)
}

/// 读封面 `(x, y)` 的 RGB（`x` 夹到边缘；`y` 由调用方先夹到 `0..ch`，
/// 调用方已保证切片长度足够）。
fn rgb_at(cover: &[u8], cw: u32, x: u32, y: u32) -> [f32; 3] {
    let x = x.min(cw - 1) as usize;
    let y = y as usize;
    let i = (y * cw as usize + x) * 4;
    [cover[i] as f32, cover[i + 1] as f32, cover[i + 2] as f32]
}

/// 横向盒式模糊（边界复制），`src`/`dst` 均为 `gw × gh` 的 f32 RGB 网格。
fn box_blur_horizontal(src: &[[f32; 3]], dst: &mut [[f32; 3]], gw: u32, gh: u32, radius: i32) {
    let gw_i = gw as i32;
    let radius = radius.max(0);
    let inv = 1.0 / (2 * radius + 1) as f32;
    for y in 0..gh as usize {
        for x in 0..gw as usize {
            let mut sum = [0.0f32; 3];
            for k in -radius..=radius {
                let xx = (x as i32 + k).clamp(0, gw_i - 1) as usize;
                let p = src[y * gw as usize + xx];
                sum[0] += p[0];
                sum[1] += p[1];
                sum[2] += p[2];
            }
            dst[y * gw as usize + x] = [sum[0] * inv, sum[1] * inv, sum[2] * inv];
        }
    }
}

/// 纵向盒式模糊（边界复制），`src`/`dst` 均为 `gw × gh` 的 f32 RGB 网格。
fn box_blur_vertical(src: &[[f32; 3]], dst: &mut [[f32; 3]], gw: u32, gh: u32, radius: i32) {
    let gh_i = gh as i32;
    let radius = radius.max(0);
    let inv = 1.0 / (2 * radius + 1) as f32;
    for y in 0..gh as usize {
        for x in 0..gw as usize {
            let mut sum = [0.0f32; 3];
            for k in -radius..=radius {
                let yy = (y as i32 + k).clamp(0, gh_i - 1) as usize;
                let p = src[yy * gw as usize + x];
                sum[0] += p[0];
                sum[1] += p[1];
                sum[2] += p[2];
            }
            dst[y * gw as usize + x] = [sum[0] * inv, sum[1] * inv, sum[2] * inv];
        }
    }
}

// ---------------------------------------------------------------------------
// bake_backdrop：整帧预乘 RGBA 背景
// ---------------------------------------------------------------------------

/// 烘焙一帧任务栏背景的全部参数（宽度 / 高度以物理像素计）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackdropParams {
    /// 窗口宽（物理 px）。
    pub width: u32,
    /// 窗口高（物理 px）。
    pub height: u32,
    /// 当前深浅主题（决定底色 / 边框色与封面色混法）。
    pub dark: bool,
    /// 背景风格（`Invalid` 等同 `Neutral`）。
    pub style: BackgroundStyle,
    /// 从封面取到的强调色；`None` 或无效时封面色回落中性。
    pub accent: Option<[u8; 3]>,
    /// 背景浓度百分比（0..=100，越界按 0..=100 夹）。
    pub strength_percent: u8,
    /// 封面模糊纹理透明度百分比（0..=100，越界按 0..=100 夹）。
    pub texture_opacity_percent: u8,
    /// 是否画底色层。
    pub base_layer: bool,
    /// 是否画封面模糊纹理层（还需要 `cover` 有效）。
    pub cover_texture: bool,
    /// 面板四边内缩（物理 px；负值按 0）。
    pub inset_px: i32,
    /// 面板圆角半径（物理 px；会夹到 `min(radius, min(w, h) / 2)`，负值按 0）。
    pub radius_px: i32,
}

/// 直通色「over」：把 `fg`（r,g,b 0..=255，a 0..=1）叠到不透明的 `dst` 上（原地）。
fn over_onto(dst: &mut [f32; 4], fg: [f32; 4]) {
    let fa = fg[3].clamp(0.0, 1.0);
    if fa <= 0.0 {
        return;
    }
    let da = dst[3].clamp(0.0, 1.0);
    let out_a = fa + da * (1.0 - fa);
    if out_a <= 0.0 {
        return;
    }
    let w_bg = da * (1.0 - fa);
    for c in 0..3 {
        dst[c] = (fg[c] * fa + dst[c] * w_bg) / out_a;
    }
    dst[3] = out_a;
}

/// 烘焙整帧背景：返回 `width × height × 4` 字节的 **预乘 RGBA**（`R,G,B,A`，行优先，无行填充）。
///
/// # 面板与图层
///
/// 默认（[`BG_PANEL_INSET_EPX`] = [`BG_PANEL_RADIUS_EPX`] = 0）面板**铺满整帧**：
/// `[0, width) × [0, height)` 的直角矩形，整帧每个像素都有覆盖（2026-12-19 用户反馈
/// 「背景没把整个 host 覆盖完全」——不能再在四周留边 / 切圆角）。
/// 若调用方显式传入非零的 `inset_px` / `radius_px`，仍按 `[inset, width − inset) ×
/// [inset, height − inset)` 的圆角矩形处理（半径 `min(radius_px, min(面板宽, 面板高) / 2)`，
/// 负值按 0）。用圆角矩形 SDF 算覆盖率：
/// `coverage = clamp(0.5 − d / BG_EDGE_FEATHER_PX, 0, 1)`（`d ≤ 0` 为面板内）。
/// 像素中心落在面板外（`d > 0`）时该像素**严格为零**——显式内缩时「面板外（含四角）」的
/// alpha 与 rgb 都是 0；无论是否内缩，面板最外一圈像素都带约 0.83 的覆盖率与 1px 边框，
/// 形成软边而不是硬切（默认铺满时即紧贴 host 四边的 1px 柔边）。
///
/// 面板内自下而上：
/// 1. **封面模糊纹理层**：`cover_texture` 且 `cover` 有效时，[`blur_cover_texture`]
///    生成面板尺寸 `(width − 2·inset) × (height − 2·inset)` 的模糊图，
///    alpha = [`background_texture_alpha`]；
/// 2. **底色层**：`base_layer` 时，[`backdrop_tint`] 的不透明色，alpha = [`background_base_alpha`]；
/// 3. **1px 边框**：圆角矩形最外 1px 环（SDF `d ∈ (−1, 0]`），[`backdrop_border`] 色，
///    alpha 按 `strength / 100` 缩放；**只叠在已有图层内容之上**——浓度为 0 或两层全关 /
///    全空时不出边框（保证这些情况下整帧全零）。
///
/// 图层在直通色空间里做 `over` 合成，最后乘覆盖率并一次性预乘成 `rgb ≤ alpha` 的字节。
///
/// # 返回值
///
/// - `width == 0`、`height == 0`、`width × height > MAX_BACKDROP_PIXELS`（16M）或乘法溢出
///   ⇒ 空 `Vec`；
/// - 其余情况（包括内缩把面板挤没的极小尺寸）⇒ 恰好 `width × height × 4` 字节，
///   面板外 / 被挤没时为全零。任何输入都不会 panic。
///
/// # 上屏提示
///
/// 输出是**预乘**的：普通 `SrcOver` 的 `SRC_ALPHA / INV_SRC_ALPHA` 混合会再乘一次
/// alpha（导致半透明处偏暗）；应使用 `ONE / INV_SRC_ALPHA`，或先反预乘再走普通混合。
pub fn bake_backdrop(cover: Option<(&[u8], u32, u32)>, params: &BackdropParams) -> Vec<u8> {
    let (width, height) = (params.width, params.height);
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let Some(pixels) = (width as u64).checked_mul(height as u64) else {
        return Vec::new();
    };
    if pixels > MAX_BACKDROP_PIXELS {
        return Vec::new();
    }
    let Some(total_len) = usize::try_from(pixels).ok().and_then(|n| n.checked_mul(4)) else {
        return Vec::new();
    };
    let mut out = vec![0u8; total_len];

    // 面板矩形：[inset, width − inset) × [inset, height − inset)；inset 负值按 0。
    let inset = params.inset_px.max(0) as i64;
    let x0 = inset;
    let x1 = width as i64 - inset;
    let y0 = inset;
    let y1 = height as i64 - inset;
    if x1 <= x0 || y1 <= y0 {
        // 面板被内缩挤没了：整帧透明（长度仍是 width×height×4），不 panic。
        return out;
    }
    let pw = (x1 - x0) as u32;
    let ph = (y1 - y0) as u32;

    let strength = params.strength_percent.min(100);
    let base_alpha = background_base_alpha(strength);
    let texture_alpha = background_texture_alpha(strength, params.texture_opacity_percent);

    // (1) 封面模糊纹理层：面板坐标系里的 pw×ph 直通 RGB（alpha 由纹理透明度决定）。
    let texture = if params.cover_texture && texture_alpha > 0 {
        cover.and_then(|(bytes, cw, ch)| {
            let bmp = blur_cover_texture(bytes, cw, ch, pw, ph);
            ((pw as usize)
                .checked_mul(ph as usize)
                .and_then(|n| n.checked_mul(4))
                .is_some_and(|need| bmp.len() == need))
            .then_some(bmp)
        })
    } else {
        None
    };

    // (2) 底色层：不透明风格色 + 浓度 alpha。
    let base = params
        .base_layer
        .then(|| backdrop_tint(params.style, params.accent, params.dark));
    let base_rgb = base.map(|c| [c.r as f32, c.g as f32, c.b as f32]).unwrap_or([0.0; 3]);
    let base_a = if base.is_some() { base_alpha as f32 / 255.0 } else { 0.0 };

    // (3) 边框：颜色 alpha 上限按浓度缩放；浓度 0 → 0。只叠在已有图层内容上（见上）。
    let border = backdrop_border(params.dark);
    let border_a = ((border.a as f32 * strength as f32 / 100.0).round().clamp(0.0, 255.0)) as u8 as f32 / 255.0;
    let border_rgb = [border.r as f32, border.g as f32, border.b as f32];
    let border_enabled = border_a > 0.0;

    // 圆角矩形 SDF 的几何量（像素中心 = x + 0.5）。
    let cx = (x0 + x1) as f32 / 2.0;
    let cy = (y0 + y1) as f32 / 2.0;
    let half_w = pw as f32 / 2.0;
    let half_h = ph as f32 / 2.0;
    let radius = (params.radius_px.max(0) as f32).min(half_w.min(half_h));
    let inner_w = (half_w - radius).max(0.0);
    let inner_h = (half_h - radius).max(0.0);

    // 每列的 `|px − cx| − (half_w − r)` 只依赖 x，预计算出来。
    let mut qx_cols = Vec::with_capacity(pw as usize);
    for x in 0..pw {
        let px = x0 as f32 + x as f32 + 0.5;
        qx_cols.push((px - cx).abs() - inner_w);
    }

    let pw_usize = pw as usize;
    let x0_usize = x0 as usize;
    let y0_usize = y0 as usize;
    let width_usize = width as usize;
    for y in 0..ph {
        let py = y0 as f32 + y as f32 + 0.5;
        let qy = (py - cy).abs() - inner_h;
        let row = y as usize * pw_usize;
        // 纹理按面板局部坐标取样；输出写回整帧坐标（x0, y0 偏移不能丢）。
        let frame_row = (y0_usize + y as usize) * width_usize + x0_usize;
        for (x, &qx) in qx_cols.iter().enumerate() {
            // 圆角矩形 SDF：负 = 面板内，正 = 面板外。

            let ox = qx.max(0.0);
            let oy = qy.max(0.0);
            let d = (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - radius;
            if d > 0.0 {
                // 像素中心在面板外（含圆角外）：保持全零，绝不写半透明脏边。
                continue;
            }
            let coverage = (0.5 - d / BG_EDGE_FEATHER_PX).clamp(0.0, 1.0);
            if coverage <= 0.0 {
                continue;
            }

            // 直通色叠层：texture（底）→ base → border（顶）。
            let mut s = [0.0f32; 4];
            if let Some(tex) = &texture {
                let i = (row + x) * 4;
                over_onto(
                    &mut s,
                    [
                        tex[i] as f32,
                        tex[i + 1] as f32,
                        tex[i + 2] as f32,
                        texture_alpha as f32 / 255.0,
                    ],
                );
            }
            if base.is_some() {
                over_onto(&mut s, [base_rgb[0], base_rgb[1], base_rgb[2], base_a]);
            }
            if border_enabled && s[3] > 0.0 && d > -1.0 {
                // 1px 边框：面板最外侧 1px 环（SDF 在 (−1, 0]）叠在图层之上。
                over_onto(&mut s, [border_rgb[0], border_rgb[1], border_rgb[2], border_a]);
            }

            let a = (s[3] * coverage).clamp(0.0, 1.0);
            if a <= 0.0 {
                continue;
            }
            let out_a = (a * 255.0).round().clamp(0.0, 255.0) as u8;
            let oi = (frame_row + x) * 4;
            // 直通色 × 最终 alpha = 预乘色；逐通道 round 后仍有 rgb ≤ alpha（round 单调）。
            out[oi] = (s[0] * a).round().clamp(0.0, 255.0) as u8;
            out[oi + 1] = (s[1] * a).round().clamp(0.0, 255.0) as u8;
            out[oi + 2] = (s[2] * a).round().clamp(0.0, 255.0) as u8;
            out[oi + 3] = out_a;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appearance::contrast_ratio;
    use crate::config::{BACKGROUND_STRENGTH_DEFAULT_PERCENT, BACKGROUND_TEXTURE_OPACITY_DEFAULT_PERCENT};

    fn px(buf: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y as usize) * (w as usize) + x as usize) * 4;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    }

    /// 每个输出像素都必须满足预乘不变量 `rgb ≤ alpha`。
    fn assert_premultiplied(buf: &[u8]) {
        for (i, p) in buf.as_chunks::<4>().0.iter().enumerate() {
            assert!(
                p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3],
                "像素 {i} 违反预乘不变量：rgb = [{}, {}, {}], a = {}",
                p[0],
                p[1],
                p[2],
                p[3]
            );
        }
    }

    fn default_params(w: u32, h: u32) -> BackdropParams {
        BackdropParams {
            width: w,
            height: h,
            dark: true,
            style: BackgroundStyle::Neutral,
            accent: None,
            strength_percent: BACKGROUND_STRENGTH_DEFAULT_PERCENT,
            texture_opacity_percent: BACKGROUND_TEXTURE_OPACITY_DEFAULT_PERCENT,
            base_layer: true,
            cover_texture: true,
            inset_px: BG_PANEL_INSET_EPX,
            radius_px: BG_PANEL_RADIUS_EPX,
        }
    }

    /// 64×32 的横向渐变封面：左蓝 → 右红（G 随行略变，避免退化成纯双色）。
    fn gradient_cover() -> Vec<u8> {
        let (cw, ch) = (64u32, 32u32);
        let mut v = Vec::with_capacity((cw * ch * 4) as usize);
        for y in 0..ch {
            for x in 0..cw {
                let t = (x as f32 / (cw - 1) as f32 * 255.0).round() as u8;
                v.extend_from_slice(&[t, 128 + y as u8 / 2, 255 - t, 255]);
            }
        }
        v
    }

    // ---- 可见性 / 帧数 / 透明度 ----

    #[test]
    fn background_visible_only_when_frosted_and_media_or_kept() {
        assert!(!background_visible(BackgroundMaterial::Transparent, true, true));
        assert!(!background_visible(BackgroundMaterial::Transparent, false, false));
        assert!(!background_visible(BackgroundMaterial::Frosted, false, false));
        assert!(background_visible(BackgroundMaterial::Frosted, true, false));
        assert!(background_visible(BackgroundMaterial::Frosted, false, true));
        assert!(background_visible(BackgroundMaterial::Frosted, true, true));
    }

    #[test]
    fn fade_frames_mirror_scrim_helper() {
        assert_eq!(TONE_GATE_HOLD_MS, 180);
        assert_eq!(TONE_GATE_HOLD_MS, THEME_DEBOUNCE_MS);
        for base in [0u32, 1, 4, 8, 12] {
            assert_eq!(background_fade_frames_for(MotionTier::Full, base), base);
            assert_eq!(background_fade_frames_for(MotionTier::Reduced, base), base.min(1));
            assert_eq!(background_fade_frames_for(MotionTier::Instant, base), base.min(1));
            for tier in [MotionTier::Full, MotionTier::Reduced, MotionTier::Instant] {
                assert_eq!(
                    background_fade_frames_for(tier, base),
                    scrim_fade_frames_for(tier, base),
                    "必须与 scrim 的语义逐点一致"
                );
            }
        }
        assert_eq!(BG_FADE_FRAMES, 8);
        assert_eq!(background_fade_frames_for(MotionTier::Full, BG_FADE_FRAMES), 8);
        assert_eq!(background_fade_frames_for(MotionTier::Reduced, BG_FADE_FRAMES), 1);
        assert_eq!(background_fade_frames_for(MotionTier::Instant, BG_FADE_FRAMES), 1);
        assert_eq!(background_fade_frames_for(MotionTier::Instant, 0), 0);
        assert_eq!(background_fade_frames_for(MotionTier::Reduced, 0), 0);
    }

    #[test]
    fn alpha_ramps_have_documented_endpoints_and_clamp() {
        assert_eq!(BG_BASE_MAX_ALPHA, 150);
        assert_eq!(BG_TEXTURE_MAX_ALPHA, 200);
        assert_eq!(background_base_alpha(0), 0);
        assert_eq!(background_base_alpha(100), 150);
        assert_eq!(background_base_alpha(32), 48, "150 × 32 / 100 = 48");
        assert_eq!(background_base_alpha(200), 150, "越界按 100 夹");
        assert_eq!(background_base_alpha(255), 150);
        let mut prev = 0u8;
        for s in 0u8..=100 {
            let a = background_base_alpha(s);
            assert!(a >= prev, "浓度必须单调：{s}");
            prev = a;
        }

        assert_eq!(background_texture_alpha(0, 100), 0);
        assert_eq!(background_texture_alpha(100, 0), 0);
        assert_eq!(background_texture_alpha(0, 0), 0);
        assert_eq!(background_texture_alpha(100, 100), 200);
        assert_eq!(
            background_texture_alpha(32, 42),
            26,
            "200 × 32 × 42 / 10000 = 26.88 → 26"
        );
        assert_eq!(background_texture_alpha(50, 50), 50);
        assert_eq!(background_texture_alpha(255, 255), 200, "两个入参都夹到 100");
        assert_eq!(background_texture_alpha(100, 255), 200);
        assert_eq!(background_texture_alpha(255, 100), 200);
        for s in [0u8, 1, 10, 32, 50, 100] {
            assert!(background_texture_alpha(s, 80) >= background_texture_alpha(s, 60));
        }
    }

    // ---- 强调色 / 底色 / 边框 ----

    #[test]
    fn accent_validity_rejects_near_black_and_near_gray() {
        assert_eq!(ACCENT_MIN_MAX_CHANNEL, 24);
        assert_eq!(ACCENT_MIN_CHROMA, 12);
        assert!(!accent_is_valid([0, 0, 0]));
        assert!(!accent_is_valid([23, 12, 12]), "max < 24 算近黑");
        assert!(accent_is_valid([24, 24, 36]), "max 刚好 24、spread 刚好 12");
        assert!(!accent_is_valid([24, 24, 35]), "spread 11 < 12 算近灰");
        assert!(!accent_is_valid([128, 128, 128]));
        assert!(!accent_is_valid([255, 255, 255]));
        assert!(!accent_is_valid([100, 100, 111]));
        assert!(accent_is_valid([100, 100, 112]));
        assert!(accent_is_valid([255, 0, 0]));
        assert!(accent_is_valid([30, 120, 200]));
        assert!(accent_is_valid([200, 220, 255]));
        assert!(accent_is_valid([255, 255, 243]), "最亮的有效强调色（spread 12）");
    }

    #[test]
    fn tint_palettes_are_opaque_distinct_and_readable() {
        let dark_neutral = backdrop_tint(BackgroundStyle::Neutral, None, true);
        let dark_cool = backdrop_tint(BackgroundStyle::Cool, None, true);
        let dark_warm = backdrop_tint(BackgroundStyle::Warm, None, true);
        let light_neutral = backdrop_tint(BackgroundStyle::Neutral, None, false);
        let light_cool = backdrop_tint(BackgroundStyle::Cool, None, false);
        let light_warm = backdrop_tint(BackgroundStyle::Warm, None, false);

        for (name, c) in [
            ("dark-neutral", dark_neutral),
            ("dark-cool", dark_cool),
            ("dark-warm", dark_warm),
        ] {
            assert_eq!(c.a, 255, "{name} 底色必须不透明");
            assert!(
                c.relative_luminance() < 0.05,
                "{name} 深色底必须压暗：{}",
                c.relative_luminance()
            );
            let white = Rgba::rgb(255, 255, 255);
            assert!(
                contrast_ratio(white, c) >= 12.0,
                "{name} 白字对比不足：{}",
                contrast_ratio(white, c)
            );
        }
        for (name, c) in [
            ("light-neutral", light_neutral),
            ("light-cool", light_cool),
            ("light-warm", light_warm),
        ] {
            assert_eq!(c.a, 255);
            assert!(
                c.relative_luminance() > 0.75,
                "{name} 浅色底必须够亮：{}",
                c.relative_luminance()
            );
            let ink = Rgba::rgb(26, 28, 32);
            assert!(
                contrast_ratio(ink, c) >= 7.0,
                "{name} 深字对比不足：{}",
                contrast_ratio(ink, c)
            );
        }
        // 三档必须彼此不同，且冷暖方向正确。
        assert_ne!(dark_neutral, dark_cool);
        assert_ne!(dark_neutral, dark_warm);
        assert_ne!(dark_cool, dark_warm);
        assert!(dark_cool.b > dark_neutral.b && dark_cool.b > dark_cool.r);
        assert!(dark_warm.r > dark_neutral.r && dark_warm.r > dark_warm.b);
        assert_ne!(light_neutral, light_cool);
        assert_ne!(light_neutral, light_warm);
        assert_ne!(light_cool, light_warm);
        assert!(light_cool.b >= light_neutral.b && light_cool.r < light_neutral.r);
        assert!(light_warm.r >= light_neutral.r && light_warm.b < light_neutral.b);

        // 文档里的具体色值。
        assert_eq!(dark_neutral, Rgba::rgb(0x1E, 0x22, 0x28));
        assert_eq!(dark_cool, Rgba::rgb(0x16, 0x26, 0x3A));
        assert_eq!(dark_warm, Rgba::rgb(0x33, 0x26, 0x1C));
        assert_eq!(light_neutral, Rgba::rgb(0xF2, 0xF3, 0xF5));
        assert_eq!(light_cool, Rgba::rgb(0xE4, 0xED, 0xF6));
        assert_eq!(light_warm, Rgba::rgb(0xF7, 0xEF, 0xE4));
    }

    #[test]
    fn cover_style_uses_valid_accent_and_falls_back_to_neutral() {
        let accent = [40, 120, 220];
        assert!(accent_is_valid(accent));
        let neutral_dark = backdrop_tint(BackgroundStyle::Neutral, None, true);
        let cover_dark = backdrop_tint(BackgroundStyle::Cover, Some(accent), true);
        assert_ne!(cover_dark, neutral_dark);
        assert_eq!(cover_dark.a, 255);
        let expected_dark = neutral_dark.mix(Rgba::rgb(accent[0], accent[1], accent[2]), COVER_DARK_ACCENT_MIX);
        assert_eq!(cover_dark, expected_dark.with_alpha(255));

        // 冷色 / 暖色即使传了 accent 也不该被污染。
        assert_eq!(
            backdrop_tint(BackgroundStyle::Cool, Some(accent), true),
            backdrop_tint(BackgroundStyle::Cool, None, true)
        );
        assert_eq!(
            backdrop_tint(BackgroundStyle::Warm, Some(accent), false),
            backdrop_tint(BackgroundStyle::Warm, None, false)
        );

        let neutral_light = backdrop_tint(BackgroundStyle::Neutral, None, false);
        let cover_light = backdrop_tint(BackgroundStyle::Cover, Some(accent), false);
        assert_ne!(cover_light, neutral_light);
        assert_eq!(cover_light.a, 255);
        let expected_light = neutral_light.mix(Rgba::rgb(accent[0], accent[1], accent[2]), COVER_LIGHT_ACCENT_MIX);
        assert_eq!(cover_light, expected_light.with_alpha(255));

        // None / 近黑 / 近灰 → 与中性逐字节相同。
        for bad in [None, Some([0, 0, 0]), Some([128, 128, 128]), Some([10, 10, 10])] {
            assert_eq!(backdrop_tint(BackgroundStyle::Cover, bad, true), neutral_dark);
            assert_eq!(backdrop_tint(BackgroundStyle::Cover, bad, false), neutral_light);
        }
        // Invalid 风格 → 中性（不管 accent 是什么）。
        assert_eq!(
            backdrop_tint(BackgroundStyle::Invalid, Some(accent), true),
            neutral_dark
        );
        assert_eq!(
            backdrop_tint(BackgroundStyle::Invalid, Some(accent), false),
            neutral_light
        );

        // 最亮的有效强调色也不能把深色底抬到白字读不清；最暗的有效强调色同理。
        let bright = [255, 255, 243];
        assert!(accent_is_valid(bright));
        let c = backdrop_tint(BackgroundStyle::Cover, Some(bright), true);
        assert!(contrast_ratio(Rgba::rgb(255, 255, 255), c) >= 4.5, "{c:?}");
        assert!(
            c.relative_luminance() < 0.2,
            "封面色深色底仍应是低亮度：{}",
            c.relative_luminance()
        );
        let dark_accent = [24, 24, 36];
        let c = backdrop_tint(BackgroundStyle::Cover, Some(dark_accent), false);
        assert!(contrast_ratio(Rgba::rgb(26, 28, 32), c) >= 7.0, "{c:?}");
        assert!(
            c.relative_luminance() > 0.5,
            "封面色浅色底仍应是高亮度：{}",
            c.relative_luminance()
        );

        // 所有有效强调色组合都保持不透明。
        for dark in [true, false] {
            for a in [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 0], [40, 120, 220]] {
                assert_eq!(backdrop_tint(BackgroundStyle::Cover, Some(a), dark).a, 255);
            }
        }
    }

    #[test]
    fn border_colors_match_contract() {
        let d = backdrop_border(true);
        assert_eq!(d, Rgba::new(255, 255, 255, BG_BORDER_ALPHA_DARK));
        assert_eq!(BG_BORDER_ALPHA_DARK, 34);
        let l = backdrop_border(false);
        assert_eq!(l.a, BG_BORDER_ALPHA_LIGHT);
        assert_eq!(BG_BORDER_ALPHA_LIGHT, 28);
        assert!(l.r <= 16 && l.g <= 16 && l.b <= 16, "浅色边框应是近黑色：{l:?}");
    }

    // ---- ToneGate ----

    #[test]
    fn tone_gate_ignores_short_flaps_and_restarts_timer() {
        let mut g = ToneGate::new(true);
        assert!(g.committed());

        // 短促闪烁：翻过去 100 ms 就回来 → 不提交，且回到已提交值会清 pending。
        assert!(!g.update(false, 1_000));
        assert!(!g.update(false, 1_100));
        assert!(!g.update(true, 1_120));
        assert!(g.committed());

        // 重新计时：起点必须是 1_210，不能吃 1_000 的旧起点。
        assert!(!g.update(false, 1_210));
        assert!(!g.update(false, 1_389), "179 ms 未到");
        assert!(g.committed(), "179 ms 边界不能提前提交");
        assert!(g.update(false, 1_390), "恰好 180 ms ⇒ 提交");
        assert!(!g.committed());
        assert!(!g.update(false, 1_390), "已提交方向不得重复报变化");
        assert!(!g.update(false, 2_000));

        // 反向同样要等满 180 ms；期间 desired 反复横跳会重置起点。
        assert!(!g.update(true, 3_000));
        assert!(!g.update(false, 3_050), "回到已提交值：清 pending");
        assert!(!g.update(true, 3_060), "新的 pending 从 3_060 起");
        assert!(!g.update(true, 3_239), "179 ms");
        assert!(!g.update(false, 3_240), "回到已提交值，再次清 pending");
        assert!(!g.update(true, 3_250));
        assert!(!g.update(true, 3_429));
        assert!(g.update(true, 3_430), "从 3_250 起满 180 ms ⇒ 提交");
        assert!(g.committed());
    }

    #[test]
    fn tone_gate_restart_on_opposite_pending_and_reset() {
        let mut g = ToneGate::new(false);
        assert!(!g.committed());
        assert!(!g.update(true, 0));
        assert!(!g.update(false, 50));
        assert!(!g.update(true, 60));
        assert!(!g.update(true, 239), "起点 60，179 ms");
        assert!(g.update(true, 240), "起点 60，恰好 180 ms");
        assert!(g.committed());

        // reset：立刻设定已提交值并清掉 pending。
        g.reset(false);
        assert!(!g.committed());
        assert!(!g.update(true, 1_000));
        g.reset(true);
        assert!(g.committed());
        assert!(!g.update(false, 1_100), "reset 必须清掉 pending");
        assert!(g.committed());
        assert!(!g.update(false, 1_279));
        assert!(g.update(false, 1_280));

        // 时间倒退（now < pending_since）不得提前提交，也不能 panic。
        let mut g = ToneGate::new(true);
        assert!(!g.update(false, 1_000));
        assert!(!g.update(false, 500), "时间倒流按 0 处理");
        assert!(g.committed());
        assert!(!g.update(false, 1_179));
        assert!(g.update(false, 1_180));

        // 初始值来自构造参数；Default 是浅色（false）。
        assert!(ToneGate::new(true).committed());
        assert!(!ToneGate::new(false).committed());
        assert!(!ToneGate::default().committed());
    }

    // ---- blur_cover_texture ----

    #[test]
    fn blur_cover_texture_rejects_invalid_inputs() {
        let cover = gradient_cover();
        // 任一维为 0 → 空。
        assert!(blur_cover_texture(&cover, 64, 32, 0, 20).is_empty());
        assert!(blur_cover_texture(&cover, 64, 32, 20, 0).is_empty());
        assert!(blur_cover_texture(&cover, 0, 32, 20, 20).is_empty());
        assert!(blur_cover_texture(&cover, 64, 0, 20, 20).is_empty());
        assert!(blur_cover_texture(&[], 0, 0, 20, 20).is_empty());
        // 切片长度不够 cw*ch*4 → 空（不 panic）。
        assert!(blur_cover_texture(&cover[..cover.len() - 1], 64, 32, 20, 20).is_empty());
        assert!(blur_cover_texture(&cover, 65, 32, 20, 20).is_empty());
        assert!(blur_cover_texture(&cover[..10], 64, 32, 20, 20).is_empty());
        // 尺寸乘法溢出 → 空。
        assert!(blur_cover_texture(&cover, u32::MAX, u32::MAX, 20, 20).is_empty());
        assert!(blur_cover_texture(&cover, u32::MAX, 2, 20, 20).is_empty());
        // 输出过大（> 16M px）→ 空，不尝试分配 GB 级缓冲。
        assert!(blur_cover_texture(&cover, 64, 32, 5_000, 5_000).is_empty());
        assert!(blur_cover_texture(&cover, 64, 32, u32::MAX, 2).is_empty());
    }

    #[test]
    fn blur_cover_texture_shape_and_opacity() {
        let cover = gradient_cover();
        for (ow, oh) in [(1u32, 1u32), (40, 20), (20, 40), (31, 7), (2, 2)] {
            let out = blur_cover_texture(&cover, 64, 32, ow, oh);
            assert_eq!(out.len(), (ow * oh * 4) as usize, "{ow}×{oh}");
            for p in out.as_chunks::<4>().0 {
                assert_eq!(p[3], 255, "纹理必须不透明（RGB 直通，alpha 255）");
            }
        }
    }

    #[test]
    fn blur_cover_texture_smooths_high_frequency_but_keeps_gradient() {
        // 1) 高频棋盘格：红蓝 1px 交替。模糊后通道方差应大幅下降。
        let (cw, ch) = (64u32, 64u32);
        let mut checker = Vec::with_capacity((cw * ch * 4) as usize);
        for y in 0..ch {
            for x in 0..cw {
                let red = (x + y) % 2 == 0;
                checker.extend_from_slice(&if red { [255, 0, 0, 255] } else { [0, 0, 255, 255] });
            }
        }
        let out = blur_cover_texture(&checker, cw, ch, cw, ch);
        assert_eq!(out.len(), (cw * ch * 4) as usize);
        let variance = |vals: &[f32]| -> f32 {
            let mean = vals.iter().sum::<f32>() / vals.len() as f32;
            vals.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() / vals.len() as f32
        };
        let src_r: Vec<f32> = checker.as_chunks::<4>().0.iter().map(|p| p[0] as f32).collect();
        let out_r: Vec<f32> = out.as_chunks::<4>().0.iter().map(|p| p[0] as f32).collect();
        let v_src = variance(&src_r);
        let v_out = variance(&out_r);
        assert!(v_src > 1000.0, "棋盘格源方差应很大：{v_src}");
        assert!(v_out < v_src * 0.05, "模糊后方差应降到 < 5%：src={v_src}, out={v_out}");
        // 相邻像素（含跨行）的跳变必须很小。
        let mut max_step = 0i32;
        for y in 0..ch {
            for x in 0..cw {
                let a = px(&out, cw, x, y);
                if x + 1 < cw {
                    let b = px(&out, cw, x + 1, y);
                    max_step = max_step.max((a[0] as i32 - b[0] as i32).abs());
                    max_step = max_step.max((a[2] as i32 - b[2] as i32).abs());
                }
                if y + 1 < ch {
                    let b = px(&out, cw, x, y + 1);
                    max_step = max_step.max((a[0] as i32 - b[0] as i32).abs());
                    max_step = max_step.max((a[2] as i32 - b[2] as i32).abs());
                }
            }
        }
        assert!(max_step <= 40, "模糊后相邻像素最大跳变 {max_step} 应很小");

        // 2) 横向黑→白渐变：模糊后仍保留从左到右的亮度走向。
        let mut gradient = Vec::with_capacity((128 * 16 * 4) as usize);
        for _y in 0..16 {
            for x in 0..128u32 {
                let v = (x * 2) as u8;
                gradient.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let out = blur_cover_texture(&gradient, 128, 16, 128, 16);
        let mean_r = |x0: u32, x1: u32| -> f32 {
            let mut sum = 0f32;
            let mut n = 0f32;
            for y in 0..16 {
                for x in x0..x1 {
                    sum += px(&out, 128, x, y)[0] as f32;
                    n += 1.0;
                }
            }
            sum / n
        };
        let left = mean_r(0, 32);
        let mid = mean_r(48, 80);
        let right = mean_r(96, 128);
        assert!(left < mid && mid < right, "应保留渐变方向：{left} / {mid} / {right}");
        assert!(right - left > 80.0, "渐变幅度不能被模糊吃掉：{left} → {right}");
        assert!(left > 15.0 && left < 90.0, "左端应是被模糊拉起来的中低值：{left}");
    }

    #[test]
    fn blur_cover_texture_center_crops_cover_fit() {
        // 60×20 封面：左绿 / 中红 / 右蓝，各 20 列。正方形输出应按中心裁成 20×20，
        // 只看到中间的红色；直接拉伸整张图则会混进绿和蓝。
        let mut cover = Vec::with_capacity((60 * 20 * 4) as usize);
        for _y in 0..20u32 {
            for x in 0..60u32 {
                let rgb = if x < 20 {
                    [0, 255, 0]
                } else if x < 40 {
                    [255, 0, 0]
                } else {
                    [0, 0, 255]
                };
                cover.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
        }
        let out = blur_cover_texture(&cover, 60, 20, 20, 20);
        assert_eq!(out.len(), 20 * 20 * 4);
        for p in out.as_chunks::<4>().0 {
            assert!(p[0] > 240, "中心裁切应全红：{p:?}");
            assert!(
                p[1] < 15 && p[2] < 15,
                "不该混入绿 / 蓝（说明没按 cover-fit 裁）：{p:?}"
            );
        }

        // 反向：20×60 封面（上绿 / 中红 / 下蓝）→ 20×20 只该看到中间红色。
        let mut cover = Vec::with_capacity((20 * 60 * 4) as usize);
        for y in 0..60u32 {
            let rgb = if y < 20 {
                [0, 255, 0]
            } else if y < 40 {
                [255, 0, 0]
            } else {
                [0, 0, 255]
            };
            for _x in 0..20 {
                cover.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
        }
        let out = blur_cover_texture(&cover, 20, 60, 20, 20);
        for p in out.as_chunks::<4>().0 {
            assert!(p[0] > 240 && p[1] < 15 && p[2] < 15, "纵向裁切应全红：{p:?}");
        }

        // 同宽高比输出保留整幅水平布局：60×20 → 60×20 不该裁掉两侧。
        let mut cover = Vec::with_capacity((60 * 20 * 4) as usize);
        for _y in 0..20u32 {
            for x in 0..60u32 {
                let rgb = if x < 20 {
                    [0, 255, 0]
                } else if x < 40 {
                    [255, 0, 0]
                } else {
                    [0, 0, 255]
                };
                cover.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
        }
        let out = blur_cover_texture(&cover, 60, 20, 60, 20);
        let left = px(&out, 60, 5, 10);
        let mid = px(&out, 60, 30, 10);
        let right = px(&out, 60, 55, 10);
        assert!(left[1] > left[0] && left[1] > left[2], "左侧应为绿：{left:?}");
        assert!(mid[0] > mid[1] && mid[0] > mid[2], "中间应为红：{mid:?}");
        assert!(right[2] > right[0] && right[2] > right[1], "右侧应为蓝：{right:?}");
    }

    // ---- bake_backdrop ----

    #[test]
    fn bake_backdrop_rejects_bad_frame_dimensions() {
        assert!(bake_backdrop(None, &default_params(0, 48)).is_empty());
        assert!(bake_backdrop(None, &default_params(200, 0)).is_empty());
        assert!(bake_backdrop(None, &default_params(0, 0)).is_empty());
        // > 16M 像素：直接空，不尝试分配。
        assert!(bake_backdrop(None, &default_params(5_000, 5_000)).is_empty());
        assert!(bake_backdrop(None, &default_params(u32::MAX, 2)).is_empty());
    }

    #[test]
    fn bake_backdrop_default_panel_covers_whole_frame_with_soft_edge() {
        // 2026-12-19 用户反馈「背景没把整个 host 覆盖完全」：默认必须铺满整个 host，
        // 不能再在四周留 4 Epx 的边、也不能切圆角把四角露出来。
        assert_eq!(BG_PANEL_INSET_EPX, 0, "默认必须铺满整个 host：内缩为 0");
        assert_eq!(BG_PANEL_RADIUS_EPX, 0, "默认必须铺满整个 host：无圆角");
        let (w, h) = (200u32, 48u32);
        let p = default_params(w, h);
        let out = bake_backdrop(None, &p);
        assert_eq!(out.len(), (w * h * 4) as usize);
        assert_premultiplied(&out);

        // 整帧都被覆盖：不存在「面板外」的全零像素（含四角）。
        for y in 0..h {
            for x in 0..w {
                assert!(px(&out, w, x, y)[3] > 0, "({x},{y}) 必须被背景覆盖，不能漏出任务栏底色");
            }
        }

        // 中心：满覆盖（coverage = 1），只有底色层 → alpha == 48，rgb = 底色 × alpha。
        let center = px(&out, w, w / 2, h / 2);
        assert_eq!(center[3], background_base_alpha(BACKGROUND_STRENGTH_DEFAULT_PERCENT));
        assert_eq!(center[3], 48);
        let tint = backdrop_tint(BackgroundStyle::Neutral, None, true);
        assert_eq!(center[0], (tint.r as f32 * 48.0 / 255.0).round() as u8);
        assert_eq!(center[1], (tint.g as f32 * 48.0 / 255.0).round() as u8);
        assert_eq!(center[2], (tint.b as f32 * 48.0 / 255.0).round() as u8);

        // 最外一圈：有覆盖但带约 0.83 的覆盖率（1px 软边）+ 1px 边框 → 介于 0 与中心之间。
        let top_outer = px(&out, w, w / 2, 0);
        assert!(
            top_outer[3] > 0 && top_outer[3] < center[3],
            "顶边应有软过渡：{top_outer:?} vs {center:?}"
        );
        assert!(
            top_outer[3] >= 40,
            "最外一圈的覆盖率应约 0.83（含边框）：{}",
            top_outer[3]
        );
        // 直角铺满：四角与四条边的最外一圈完全一致，不会在四角露出底层。
        for (x, y) in [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1)] {
            assert_eq!(
                px(&out, w, x, y),
                top_outer,
                "四角 ({x},{y}) 必须与边中间同样被覆盖（无圆角）"
            );
        }
        assert_eq!(px(&out, w, 0, h / 2), top_outer, "左边最外一列");
        assert_eq!(px(&out, w, w - 1, h / 2), top_outer, "右边最外一列");
        assert_eq!(px(&out, w, w / 2, h - 1), top_outer, "底边最外一行");

        // 1px 边框：最外一圈是白线叠在底色上（比内一圈亮、比内一圈红通道高）。
        let inner_px = px(&out, w, w / 2, 1);
        assert!(
            top_outer[0] > inner_px[0],
            "顶边最外一行应带边框高光：{top_outer:?} vs {inner_px:?}"
        );
        // 边框只占 1px：第二行起与中心一致（不再叠边框，覆盖率也是 1）。
        assert_eq!(inner_px, center);
        assert_eq!(px(&out, w, w / 2, 2), center);
        // 左右边与底边同样有边框高光。
        assert!(px(&out, w, 0, h / 2)[0] > center[0], "左边最外一列应带边框高光");
        assert!(px(&out, w, w - 1, h / 2)[0] > center[0], "右边最外一列应带边框高光");
        assert!(px(&out, w, w / 2, h - 1)[0] > center[0], "底边最外一行应带边框高光");
    }

    #[test]
    fn bake_backdrop_strength_zero_is_all_transparent() {
        let cover = gradient_cover();
        for style in [
            BackgroundStyle::Neutral,
            BackgroundStyle::Cover,
            BackgroundStyle::Invalid,
        ] {
            let mut p = default_params(96, 32);
            p.strength_percent = 0;
            p.style = style;
            p.accent = Some([40, 120, 220]);
            p.base_layer = true;
            p.cover_texture = true;
            let out = bake_backdrop(Some((&cover, 64, 32)), &p);
            assert_eq!(out.len(), 96 * 32 * 4);
            assert!(out.iter().all(|&b| b == 0), "浓度 0 ⇒ 连边框一起全透明（{style:?}）");
        }
    }

    #[test]
    fn bake_backdrop_without_layers_is_all_zero() {
        let cover = gradient_cover();
        let mut p = default_params(96, 32);
        p.strength_percent = 100;
        p.base_layer = false;
        p.cover_texture = false;
        let out = bake_backdrop(Some((&cover, 64, 32)), &p);
        assert_eq!(out.len(), 96 * 32 * 4);
        assert!(out.iter().all(|&b| b == 0), "两层全关 ⇒ 全零（边框也不能单独冒出来）");

        // 开了纹理层但没有封面 / 封面无效：等同于空，同样全零。
        let mut p = default_params(96, 32);
        p.base_layer = false;
        p.cover_texture = true;
        let out = bake_backdrop(None, &p);
        assert!(out.iter().all(|&b| b == 0), "纹理层没有封面内容 ⇒ 全零");
        let out = bake_backdrop(Some((&cover[..8], 64, 32)), &p);
        assert!(out.iter().all(|&b| b == 0), "封面切片太短 ⇒ 当没有封面 ⇒ 全零");
        let out = bake_backdrop(Some((&cover, 64, 0)), &p);
        assert!(out.iter().all(|&b| b == 0), "封面宽高为 0 ⇒ 当没有封面 ⇒ 全零");

        // 纹理透明度 0 且底色层关：纹理层没有内容 → 仍全零。
        let mut p = default_params(96, 32);
        p.base_layer = false;
        p.texture_opacity_percent = 0;
        let out = bake_backdrop(Some((&cover, 64, 32)), &p);
        assert!(out.iter().all(|&b| b == 0), "纹理透明度 0 ⇒ 纹理层没有内容");
    }

    #[test]
    fn bake_backdrop_texture_only_is_non_uniform() {
        let cover = gradient_cover();
        let (w, h) = (120u32, 40u32);
        let mut p = default_params(w, h);
        p.base_layer = false;
        p.cover_texture = true;
        p.strength_percent = 60;
        p.texture_opacity_percent = 80;
        let out = bake_backdrop(Some((&cover, 64, 32)), &p);
        assert_eq!(out.len(), (w * h * 4) as usize);
        assert_premultiplied(&out);

        // 中心：满覆盖 + 只有纹理层 → alpha == 纹理层 alpha == 96。
        let center = px(&out, w, w / 2, h / 2);
        assert_eq!(center[3], background_texture_alpha(60, 80));
        assert_eq!(center[3], 96);

        // 非均匀：左蓝右红（渐变封面的 r 从左到右增大、b 减小）。
        let left = px(&out, w, w / 3, h / 2);
        let right = px(&out, w, w * 2 / 3, h / 2);
        assert_ne!(left, right, "只开纹理层时画面必须有渐变，不能是均匀底色");
        assert!(right[0] > left[0] + 20, "右半应更红：{left:?} vs {right:?}");
        assert!(left[2] > right[2] + 20, "左半应更蓝：{left:?} vs {right:?}");
        assert!(left[3] > 0 && right[3] > 0);
        assert!(left[3] < 255 && right[3] < 255, "纹理层应是半透明的（alpha 96）");

        // 且不等于中性底色的预乘值（证明确实是纹理，而不是底色）。
        let tint = backdrop_tint(BackgroundStyle::Neutral, None, true);
        let base_only = [
            tint.r as f32 * 96.0 / 255.0,
            tint.g as f32 * 96.0 / 255.0,
            tint.b as f32 * 96.0 / 255.0,
        ];
        assert!(
            (center[0] as f32 - base_only[0]).abs() > 5.0
                || (center[1] as f32 - base_only[1]).abs() > 5.0
                || (center[2] as f32 - base_only[2]).abs() > 5.0,
            "只开纹理层时中心应是纹理色而不是底色：{center:?} vs {base_only:?}"
        );

        // 默认铺满整帧：四角与最外圈也有覆盖（只是带约 0.83 的羽化 + 1px 边框），
        // 不再出现「面板外」的透明边。
        let corner = px(&out, w, 0, 0);
        let right_edge = px(&out, w, w - 1, h / 2);
        assert!(corner[3] > 0, "四角也必须被背景覆盖：{corner:?}");
        assert!(right_edge[3] > 0, "右边缘也必须被背景覆盖：{right_edge:?}");
        assert!(
            corner[3] < center[3] && right_edge[3] < center[3],
            "最外圈的覆盖率应低于中心（羽化边）：{corner:?} / {right_edge:?} vs {center:?}"
        );
    }

    #[test]
    fn bake_backdrop_base_only_matches_tint_and_layer_order() {
        let (w, h) = (80u32, 32u32);
        let mut p = default_params(w, h);
        p.cover_texture = false;
        p.base_layer = true;
        p.strength_percent = 100;
        p.style = BackgroundStyle::Warm;
        let out = bake_backdrop(None, &p);
        let center = px(&out, w, w / 2, h / 2);
        let tint = backdrop_tint(BackgroundStyle::Warm, None, true);
        assert_eq!(center[3], BG_BASE_MAX_ALPHA);
        let a = BG_BASE_MAX_ALPHA as f32 / 255.0;
        assert_eq!(
            center,
            [
                (tint.r as f32 * a).round() as u8,
                (tint.g as f32 * a).round() as u8,
                (tint.b as f32 * a).round() as u8,
                150
            ],
            "浓度 100% + 满覆盖 ⇒ 底色 × alpha 的预乘值"
        );

        // 底色层在纹理层之上：同一封面、同浓度，开底色后总 alpha 更大、红蓝差被压小。
        let cover = gradient_cover();
        let mut p = default_params(w, h);
        p.strength_percent = 60;
        p.texture_opacity_percent = 100;
        p.base_layer = false;
        let texture_only = bake_backdrop(Some((&cover, 64, 32)), &p);
        p.base_layer = true;
        let both = bake_backdrop(Some((&cover, 64, 32)), &p);
        let c0 = px(&texture_only, w, w / 2, h / 2);
        let c1 = px(&both, w, w / 2, h / 2);
        assert!(c1[3] > c0[3], "叠了底色后总 alpha 应变大：{} vs {}", c0[3], c1[3]);
        let spread0 = (c0[0] as i32 - c0[2] as i32).abs() as f32 / c0[3].max(1) as f32;
        let spread1 = (c1[0] as i32 - c1[2] as i32).abs() as f32 / c1[3].max(1) as f32;
        assert!(spread1 < spread0, "底色层应压在纹理层之上：{spread0} → {spread1}");
        assert_premultiplied(&both);
    }

    #[test]
    fn bake_backdrop_invalid_style_equals_neutral_and_cover_differs() {
        let (w, h) = (96u32, 32u32);
        let mut p = default_params(w, h);
        p.strength_percent = 70;
        p.accent = Some([40, 120, 220]);
        p.style = BackgroundStyle::Invalid;
        let invalid = bake_backdrop(None, &p);
        p.style = BackgroundStyle::Neutral;
        let neutral = bake_backdrop(None, &p);
        assert_eq!(invalid, neutral, "非法风格必须与中性逐字节相同（不能 panic / NaN）");

        p.style = BackgroundStyle::Cover;
        let cover_tint = bake_backdrop(None, &p);
        assert_ne!(cover_tint, neutral, "合法强调色下封面色应与中性不同");
        assert_premultiplied(&cover_tint);

        // accent 无效 / 缺失 → 与中性相同。
        for bad in [None, Some([0, 0, 0]), Some([128, 128, 128])] {
            p.style = BackgroundStyle::Cover;
            p.accent = bad;
            assert_eq!(bake_backdrop(None, &p), neutral, "无效 accent 应回落中性：{bad:?}");
        }
        // Invalid 带无效 accent 也不得 panic。
        p.style = BackgroundStyle::Invalid;
        p.accent = None;
        assert_eq!(bake_backdrop(None, &p), neutral);

        // 浅色主题同理。
        p.dark = false;
        p.style = BackgroundStyle::Neutral;
        let neutral_light = bake_backdrop(None, &p);
        p.style = BackgroundStyle::Invalid;
        assert_eq!(bake_backdrop(None, &p), neutral_light);
    }

    #[test]
    fn bake_backdrop_tiny_and_odd_geometry_never_panics() {
        // 显式 inset=4 的 8×8 → 面板被挤没：返回全零缓冲（不是空 Vec），不 panic。
        let mut p = default_params(8, 8);
        p.inset_px = 4;
        let out = bake_backdrop(None, &p);
        assert_eq!(out.len(), 8 * 8 * 4);
        assert!(out.iter().all(|&b| b == 0), "面板被内缩挤没时应是透明帧");

        // inset 比半宽还大 / 负数 / 半径离谱 / 1×1 等极端几何都不许 panic。
        for (w, h) in [
            (1u32, 1u32),
            (1, 2),
            (2, 1),
            (2, 2),
            (3, 5),
            (5, 3),
            (8, 8),
            (9, 9),
            (7, 13),
            (40, 3),
            (3, 40),
        ] {
            for inset in [-3i32, 0, 1, 2, 4, 7, 50] {
                for radius in [-5i32, 0, 1, 8, 100] {
                    let mut p = default_params(w, h);
                    p.inset_px = inset;
                    p.radius_px = radius;
                    p.strength_percent = 80;
                    let out = bake_backdrop(None, &p);
                    assert_eq!(
                        out.len(),
                        (w as usize) * (h as usize) * 4,
                        "{w}×{h} inset={inset} radius={radius}"
                    );
                    assert_premultiplied(&out);
                }
            }
        }

        // 1×1 且 inset=0 / radius=0：仍能画出约半个像素的覆盖（alpha > 0）。
        let mut p = default_params(1, 1);
        p.inset_px = 0;
        p.radius_px = 0;
        p.strength_percent = 100;
        let out = bake_backdrop(None, &p);
        assert_eq!(out.len(), 4);
        assert!(out[3] > 0, "1×1 面板中心应仍有覆盖：{out:?}");
        assert_premultiplied(&out);

        // inset 全 0 + 半径 0：整帧都在面板里（最外圈也要有像素）。
        let mut p = default_params(10, 6);
        p.inset_px = 0;
        p.radius_px = 0;
        p.strength_percent = 100;
        let out = bake_backdrop(None, &p);
        assert_premultiplied(&out);
        assert!(px(&out, 10, 0, 0)[3] > 0, "inset=0 时左上角像素应在面板内");
        assert!(px(&out, 10, 9, 5)[3] > 0);
    }

    #[test]
    fn bake_backdrop_size_fuzz_1_to_40_never_panics_and_keeps_invariants() {
        let cover = gradient_cover();
        let mut checked = 0u32;
        for w in 1..=40u32 {
            for h in 1..=40u32 {
                let idx = (w * 41 + h) as usize;
                let mut p = default_params(w, h);
                p.dark = idx.is_multiple_of(2);
                p.style = BackgroundStyle::ALL[idx % 4];
                p.accent = if idx.is_multiple_of(3) {
                    Some([40, 120, 220])
                } else {
                    None
                };
                p.strength_percent = [0u8, 1, 17, 32, 64, 100, 200][idx % 7];
                p.texture_opacity_percent = [0u8, 42, 100, 255][idx % 4];
                p.base_layer = !idx.is_multiple_of(5);
                p.cover_texture = !idx.is_multiple_of(3);
                p.inset_px = (idx % 9) as i32 - 2;
                p.radius_px = [0i32, 1, 3, 8, 100, -1][idx % 6];
                let cov = if idx.is_multiple_of(2) {
                    Some((&cover[..], 64u32, 32u32))
                } else {
                    None
                };
                let out = bake_backdrop(cov, &p);
                assert_eq!(
                    out.len(),
                    (w as usize) * (h as usize) * 4,
                    "尺寸 {w}×{h} 必须返回 width*height*4 字节"
                );
                assert_premultiplied(&out);

                // 面板外（inset > 0 且面板没有挤没时）必须严格为零。
                let inset = p.inset_px.max(0) as u32;
                if inset > 0 && inset * 2 < w && inset * 2 < h {
                    assert_eq!(px(&out, w, 0, 0), [0, 0, 0, 0], "{w}×{h} 左上角必须全零");
                    assert_eq!(px(&out, w, w - 1, h - 1), [0, 0, 0, 0], "{w}×{h} 右下角必须全零");
                    assert_eq!(px(&out, w, w - 1, 0), [0, 0, 0, 0], "{w}×{h} 右上角必须全零");
                }

                // 非法封面（切片太短 / 零维）不得 panic，且结果等同没有封面。
                if idx.is_multiple_of(11) {
                    let bad = bake_backdrop(Some((&cover[..3], 64, 32)), &p);
                    assert_eq!(bad.len(), out.len());
                    assert_premultiplied(&bad);
                    let none = bake_backdrop(None, &p);
                    assert_eq!(bad, none, "非法封面应等同没有封面");

                    let zero_dim = bake_backdrop(Some((&cover, 0, 32)), &p);
                    assert_eq!(zero_dim, none, "零维封面应等同没有封面");
                }
                checked += 1;
            }
        }
        assert_eq!(checked, 1600, "1..=40 × 1..=40 全部尺寸都要跑过");
    }
}
