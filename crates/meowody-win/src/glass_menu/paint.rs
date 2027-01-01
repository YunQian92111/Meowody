// SPDX-License-Identifier: GPL-3.0-only
//! 右键菜单的绘制：调色板、薄染色层 / 文字描边、文本遮罩、封面、整帧合成。
//!
//! v2.4：菜单不再抓屏 / 烘焙底图。玻璃 / 磨砂档的实时底图由菜单窗正后方的兄弟底板窗
//! （`menu_common::MenuBackdrop`）提供，本模块只画半透明染色层、投影、边框和内容。
//!
//! 坐标系约定：
//! * 逻辑坐标（下一节里的常量与 `Layout` 里的矩形）是 **菜单局部坐标**，单位 1/96 英寸；
//!   菜单左上角是 (0, 0)，尺寸 296×258（6 项：3 播放控制 + 3 操作行）。窗口比菜单大一圈（四周留出投影的位置），
//!   逻辑窗口原点对应的菜单坐标是 (-40, -20)。
//! * 设备像素坐标是窗口内的物理像素；换算 `wx = (lx + OFF_X) * scale`。

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;
use std::sync::{Mutex, OnceLock};

use cosmic_text::{
    Attrs, Buffer, CacheKey, Family, FontSystem, Metrics, Shaping, SwashCache, SwashContent, Weight, Wrap,
};
use windows::Win32::Foundation::{COLORREF, HWND, POINT, SIZE};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
    HGDIOBJ, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{ULW_ALPHA, UpdateLayeredWindow};

use super::icons::{self, Icon};
use super::{Effect, FRect, Layout, MENU_H, MENU_W, MenuModel, MenuSession, OFF_X, OFF_Y, Theme};

// ===========================================================================
// 基础数学 / 颜色
// ===========================================================================

#[inline]
pub(crate) fn rgb(r: u8, g: u8, b: u8) -> [f32; 3] {
    [r as f32, g as f32, b as f32]
}

#[inline]
pub(crate) fn lerp3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

fn lerp_stops(stops: &[(f32, [f32; 3])], t: f32) -> [f32; 3] {
    if t <= stops[0].0 {
        return stops[0].1;
    }
    for w in stops.windows(2) {
        let (t0, c0) = w[0];
        let (t1, c1) = w[1];
        if t <= t1 {
            let k = if (t1 - t0).abs() < 1e-6 {
                0.0
            } else {
                (t - t0) / (t1 - t0)
            };
            return lerp3(c0, c1, k);
        }
    }
    stops[stops.len() - 1].1
}

/// 圆角矩形有向距离：内部为负，外部为正（单位 = 调用方给出的坐标单位）。
#[inline]
pub(crate) fn rr_sdf(px: f32, py: f32, x0: f32, y0: f32, w: f32, h: f32, radius: f32) -> f32 {
    let cx = x0 + w * 0.5;
    let cy = y0 + h * 0.5;
    let hx = (w * 0.5 - radius).max(0.0);
    let hy = (h * 0.5 - radius).max(0.0);
    let dx = (px - cx).abs() - hx;
    let dy = (py - cy).abs() - hy;
    let ox = dx.max(0.0);
    let oy = dy.max(0.0);
    (ox * ox + oy * oy).sqrt() + dx.max(dy).min(0.0) - radius
}

/// 把 straight 颜色按 alpha 叠到预乘 BGRA 像素上（`u32` = `0xAARRGGBB`，内存序 BGRA）。
#[inline]
pub(crate) fn over_u32(px: u32, color: [f32; 3], alpha: f32) -> u32 {
    let a = alpha.clamp(0.0, 1.0);
    if a <= 0.0 {
        return px;
    }
    let da = ((px >> 24) & 0xff) as f32 / 255.0;
    let db = (px & 0xff) as f32;
    let dg = ((px >> 8) & 0xff) as f32;
    let dr = ((px >> 16) & 0xff) as f32;
    let inv = 1.0 - a;
    let nr = color[0] * a + dr * inv;
    let ng = color[1] * a + dg * inv;
    let nb = color[2] * a + db * inv;
    let na = a + da * inv;
    let a8 = (na.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
    let r8 = ((nr.clamp(0.0, 255.0) + 0.5) as u32).min(a8);
    let g8 = ((ng.clamp(0.0, 255.0) + 0.5) as u32).min(a8);
    let b8 = ((nb.clamp(0.0, 255.0) + 0.5) as u32).min(a8);
    (a8 << 24) | (r8 << 16) | (g8 << 8) | b8
}

#[inline]
fn over_px(dst: [f32; 4], color: [f32; 3], alpha: f32) -> [f32; 4] {
    let a = alpha.clamp(0.0, 1.0);
    let inv = 1.0 - a;
    [
        color[0] * a + dst[0] * inv,
        color[1] * a + dst[1] * inv,
        color[2] * a + dst[2] * inv,
        a + dst[3] * inv,
    ]
}

fn quantize(layer: &[[f32; 4]]) -> Vec<u32> {
    layer
        .iter()
        .map(|p| {
            let a = (p[3].clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
            let r = ((p[0].clamp(0.0, 255.0) + 0.5) as u32).min(a);
            let g = ((p[1].clamp(0.0, 255.0) + 0.5) as u32).min(a);
            let b = ((p[2].clamp(0.0, 255.0) + 0.5) as u32).min(a);
            (a << 24) | (r << 16) | (g << 8) | b
        })
        .collect()
}

/// 单通道可分离箱式模糊（滑动窗口；边缘 clamp 复制），用于面板投影 / 主按钮投影等静态光栅。
fn box_blur_scalar(buf: &mut [f32], w: usize, h: usize, radius: usize, passes: u32) {
    if radius == 0 || w == 0 || h == 0 {
        return;
    }
    let r = radius.min(w.saturating_add(h)).min(512);
    let mut tmp = vec![0f32; w * h];
    let div = (2 * r + 1) as f32;
    for _ in 0..passes {
        for y in 0..h {
            let row = &buf[y * w..(y + 1) * w];
            let out = &mut tmp[y * w..(y + 1) * w];
            let mut sum = 0f32;
            for k in 0..=r {
                sum += row[k.min(w - 1)];
            }
            sum += row[0] * r as f32;
            out[0] = sum / div;
            for x in 1..w {
                let add = row[(x + r).min(w - 1)];
                let rem = row[(x - 1).saturating_sub(r)];
                sum += add - rem;
                out[x] = sum / div;
            }
        }
        for x in 0..w {
            let mut sum = 0f32;
            for k in 0..=r {
                sum += tmp[k.min(h - 1) * w + x];
            }
            sum += tmp[x] * r as f32;
            buf[x] = sum / div;
            for y in 1..h {
                let add = tmp[(y + r).min(h - 1) * w + x];
                let rem = tmp[(y - 1).saturating_sub(r) * w + x];
                sum += add - rem;
                buf[y * w + x] = sum / div;
            }
        }
    }
}

// ===========================================================================
// 调色板（与玻璃菜单设计稿的 token 一一对应）
// ===========================================================================

pub(crate) struct Palette {
    pub text: [f32; 3],
    pub text2: [f32; 3],
    pub text3: [f32; 3],
    pub bg_top: [f32; 3],
    pub bg_bot: [f32; 3],
    /// 玻璃档染色层 alpha（v2.4：深色 26–28% / 浅色 32–34% 量级，直接作用于透明窗口）。
    pub bg_top_a: f32,
    pub bg_bot_a: f32,
    /// 磨砂档染色层 alpha（v2.4：深色 30–34% / 浅色 36–40% 量级，叠在系统模糊底板之上）。
    pub frosted_top_a: f32,
    pub frosted_bot_a: f32,
    pub solid_top: [f32; 3],
    pub solid_bot: [f32; 3],
    pub border: [f32; 3],
    pub border_a: f32,
    pub outer_ring_a: f32,
    pub highlight_a: f32,
    pub line: [f32; 3],
    pub line_a: f32,
    pub row_hover: [f32; 3],
    pub row_hover_a: f32,
    pub icon: [f32; 3],
    pub transport_text: [f32; 3],
    pub row_press_scale: f32,
    pub primary_top: [f32; 3],
    /// v2.2 主按钮已改为纯色，`primary_bot` 仅保留为同值目标快照（测试读取）。
    #[cfg(test)]
    pub primary_bot: [f32; 3],
    pub primary_text: [f32; 3],
    pub primary_shadow: [f32; 3],
    pub primary_shadow_a: f32,
    pub primary_hover_overlay: [f32; 3],
    pub primary_hover_a: f32,
    pub primary_pressed_overlay: [f32; 3],
    pub primary_pressed_a: f32,
    pub progress_rest: [f32; 3],
    pub progress_rest_a: f32,
    pub ring_rest: [f32; 3],
    pub ring_rest_a: f32,
    pub accent_soft: [f32; 3],
    /// v2.2 进度条已播段：使用唯一强调色，不再用青→紫渐变。
    pub accent: [f32; 3],
    pub danger: [f32; 3],
    pub danger_bg: [f32; 3],
    pub danger_bg_a: f32,
    pub focus: [f32; 3],
    /// v2.4：文字描边（深色主题黑晕 / 浅色主题白晕），在字形遮罩外扩一圈先画。
    pub text_stroke: [f32; 3],
    pub text_stroke_a: f32,
    pub shadow: [f32; 3],
    pub shadow_alpha: [f32; 2],
    pub cover_glow: [f32; 3],
    pub cover_glow_a: f32,
}

pub(crate) fn palette(theme: Theme) -> Palette {
    match theme {
        Theme::Dark => Palette {
            text: rgb(245, 245, 247),
            text2: rgb(188, 190, 198),
            text3: rgb(170, 173, 184),
            bg_top: rgb(34, 34, 38),
            bg_bot: rgb(28, 28, 32),
            bg_top_a: 0.26,
            bg_bot_a: 0.28,
            frosted_top_a: 0.30,
            frosted_bot_a: 0.34,
            solid_top: rgb(40, 40, 44),
            solid_bot: rgb(32, 32, 36),
            border: rgb(255, 255, 255),
            border_a: 0.0,
            outer_ring_a: 0.0,
            highlight_a: 0.0,
            line: rgb(255, 255, 255),
            line_a: 0.24,
            row_hover: rgb(255, 255, 255),
            row_hover_a: 0.14,
            icon: rgb(188, 190, 198),
            transport_text: rgb(245, 245, 247),
            row_press_scale: 1.9,
            primary_top: rgb(10, 132, 255),
            #[cfg(test)]
            primary_bot: rgb(10, 132, 255),
            primary_text: rgb(6, 18, 31),
            primary_shadow: rgb(0, 0, 0),
            primary_shadow_a: 0.24,
            primary_hover_overlay: rgb(255, 255, 255),
            primary_hover_a: 0.10,
            primary_pressed_overlay: rgb(0, 0, 0),
            primary_pressed_a: 0.12,
            progress_rest: rgb(255, 255, 255),
            progress_rest_a: 0.22,
            ring_rest: rgb(255, 255, 255),
            ring_rest_a: 0.16,
            accent_soft: rgb(90, 176, 255),
            accent: rgb(10, 132, 255),
            danger: rgb(255, 120, 110),
            danger_bg: rgb(255, 69, 58),
            danger_bg_a: 0.14,
            focus: rgb(141, 196, 255),
            text_stroke: rgb(0, 0, 0),
            text_stroke_a: 0.84,
            shadow: rgb(0, 0, 0),
            shadow_alpha: [0.55, 0.32],
            cover_glow: rgb(94, 175, 255),
            cover_glow_a: 0.16,
        },
        Theme::Light => Palette {
            text: rgb(29, 29, 31),
            text2: rgb(100, 105, 114),
            text3: rgb(98, 103, 113),
            bg_top: rgb(250, 250, 252),
            bg_bot: rgb(247, 247, 249),
            bg_top_a: 0.32,
            bg_bot_a: 0.34,
            frosted_top_a: 0.36,
            frosted_bot_a: 0.40,
            solid_top: rgb(252, 252, 254),
            solid_bot: rgb(246, 246, 248),
            border: rgb(0, 0, 0),
            border_a: 0.16,
            outer_ring_a: 0.075,
            // 用户反馈白边明显：浅色菜单不再画顶部白色内高光，也不再用白色文字描边。
            highlight_a: 0.0,
            line: rgb(60, 60, 67),
            line_a: 0.22,
            row_hover: rgb(60, 60, 67),
            row_hover_a: 0.10,
            icon: rgb(100, 105, 114),
            transport_text: rgb(29, 29, 31),
            row_press_scale: 2.1,
            primary_top: rgb(0, 104, 224),
            #[cfg(test)]
            primary_bot: rgb(0, 104, 224),
            primary_text: rgb(255, 255, 255),
            primary_shadow: rgb(0, 0, 0),
            primary_shadow_a: 0.16,
            primary_hover_overlay: rgb(255, 255, 255),
            primary_hover_a: 0.08,
            primary_pressed_overlay: rgb(0, 0, 0),
            primary_pressed_a: 0.12,
            progress_rest: rgb(26, 34, 52),
            progress_rest_a: 0.16,
            ring_rest: rgb(26, 34, 52),
            ring_rest_a: 0.11,
            accent_soft: rgb(0, 102, 204),
            accent: rgb(0, 122, 255),
            danger: rgb(190, 15, 25),
            danger_bg: rgb(255, 59, 48),
            danger_bg_a: 0.14,
            focus: rgb(0, 102, 204),
            text_stroke: rgb(255, 255, 255),
            text_stroke_a: 0.0,
            shadow: rgb(37, 49, 76),
            shadow_alpha: [0.26, 0.13],
            cover_glow: rgb(35, 89, 160),
            cover_glow_a: 0.20,
        },
    }
}

// ===========================================================================
// 小工具：逻辑矩形 → 像素循环
// ===========================================================================

fn px_box(layout: &Layout, r: FRect, pad: f32) -> (i32, i32, i32, i32) {
    let s = layout.scale;
    let x0 = (((r.x - pad + OFF_X) * s).floor() as i32).max(0);
    let y0 = (((r.y - pad + OFF_Y) * s).floor() as i32).max(0);
    let x1 = (((r.x + r.w + pad + OFF_X) * s).ceil() as i32).min(layout.win_w);
    let y1 = (((r.y + r.h + pad + OFF_Y) * s).ceil() as i32).min(layout.win_h);
    (x0, y0, x1, y1)
}

#[inline]
fn to_logical(layout: &Layout, x: i32, y: i32) -> (f32, f32) {
    let s = layout.scale;
    ((x as f32 + 0.5) / s - OFF_X, (y as f32 + 0.5) / s - OFF_Y)
}

/// 实心圆角矩形。
pub(crate) fn fill_rrect(px: &mut [u32], layout: &Layout, r: FRect, radius: f32, color: [f32; 3], alpha: f32) {
    if alpha <= 0.0 || r.w <= 0.0 || r.h <= 0.0 {
        return;
    }
    let s = layout.scale;
    let w = layout.win_w as usize;
    let (x0, y0, x1, y1) = px_box(layout, r, 1.0);
    for y in y0..y1 {
        for x in x0..x1 {
            let (lx, ly) = to_logical(layout, x, y);
            let d = rr_sdf(lx, ly, r.x, r.y, r.w, r.h, radius) * s;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                let i = y as usize * w + x as usize;
                px[i] = over_u32(px[i], color, alpha * cov);
            }
        }
    }
}

/// 圆角矩形描边：贴着外缘向内 `thickness` 逻辑像素的环带。
pub(crate) fn stroke_rrect(
    px: &mut [u32],
    layout: &Layout,
    r: FRect,
    radius: f32,
    color: [f32; 3],
    alpha: f32,
    thickness: f32,
) {
    if alpha <= 0.0 {
        return;
    }
    let s = layout.scale;
    let w = layout.win_w as usize;
    let (x0, y0, x1, y1) = px_box(layout, r, 1.0);
    for y in y0..y1 {
        for x in x0..x1 {
            let (lx, ly) = to_logical(layout, x, y);
            let d = rr_sdf(lx, ly, r.x, r.y, r.w, r.h, radius) * s;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            let cov_in = (0.5 - (d + thickness * s)).clamp(0.0, 1.0);
            let band = cov - cov_in;
            if band > 0.001 {
                let i = y as usize * w + x as usize;
                px[i] = over_u32(px[i], color, alpha * band);
            }
        }
    }
}

/// 圆（`cx, cy, r` 为逻辑坐标 / 半径）。
fn fill_circle(px: &mut [u32], layout: &Layout, cx: f32, cy: f32, r: f32, color: [f32; 3], alpha: f32) {
    if alpha <= 0.0 || r <= 0.0 {
        return;
    }
    let s = layout.scale;
    let w = layout.win_w as usize;
    let (x0, y0, x1, y1) = px_box(
        layout,
        FRect {
            x: cx - r,
            y: cy - r,
            w: r * 2.0,
            h: r * 2.0,
        },
        1.0,
    );
    for y in y0..y1 {
        for x in x0..x1 {
            let (lx, ly) = to_logical(layout, x, y);
            let dist = ((lx - cx).powi(2) + (ly - cy).powi(2)).sqrt();
            let cov = (0.5 - (dist - r) * s).clamp(0.0, 1.0);
            if cov > 0.0 {
                let i = y as usize * w + x as usize;
                px[i] = over_u32(px[i], color, alpha * cov);
            }
        }
    }
}

// ===========================================================================
// 文本遮罩（GDI → 覆盖率）
// ===========================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextKind {
    Title,
    Sub,
    Time,
    Button,
    Primary,
    Row,
    /// 批次 11：托盘头部产品名（14.0 / 600 / ls 0）。
    TrayTitle,
    /// 批次 11：托盘头部版本号（12.0 / 400 / ls 0）。
    TraySub,
    /// 批次 11：托盘头部右侧状态文案（12.0 / 400 / ls 0）。
    TrayLive,
    /// v2.1 §4.4：行尾热键提示 / 眉题右侧状态标签（11.5 / 400 / ls 0）。
    Hint,
}

impl TextKind {
    fn idx(self) -> u8 {
        match self {
            TextKind::Title => 1,
            TextKind::Sub => 2,
            TextKind::Time => 3,
            TextKind::Button => 4,
            TextKind::Primary => 5,
            TextKind::Row => 6,
            TextKind::TrayTitle => 7,
            TextKind::TraySub => 8,
            TextKind::TrayLive => 9,
            TextKind::Hint => 10,
        }
    }

    /// (字号逻辑 px, 真实字重)
    ///
    /// 下一轮 P2（cosmic-text / swash 管线）：字号 / 字重按方案表调整，字距统一归零
    /// （GDI 时代 0.1–0.2px 的 tracking 是以整数 pen 丢失亚像素为代价的补偿，已不需要）。
    fn spec(self) -> (f32, u16) {
        match self {
            TextKind::Title => (14.0, 600),
            TextKind::Sub => (12.0, 400),
            TextKind::Time => (11.5, 400),
            TextKind::Button => (12.5, 400),
            TextKind::Primary => (12.5, 500),
            TextKind::Row => (13.5, 400),
            TextKind::TrayTitle => (14.0, 600),
            TextKind::TraySub => (12.0, 400),
            TextKind::TrayLive => (12.0, 400),
            TextKind::Hint => (11.5, 400),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TextMask {
    pub w: i32,
    pub h: i32,
    pub cov: Vec<u8>,
    /// 墨迹包围盒（mask 像素坐标，左闭右开）。
    pub ink: Option<(i32, i32, i32, i32)>,
    /// v2.4：描边用的膨胀遮罩（每像素取半径 `stroke_r` 内邻域最大覆盖率）。
    pub stroke_cov: Vec<u8>,
    pub stroke_w: i32,
    pub stroke_h: i32,
    pub stroke_r: i32,
}

/// 遮罩缓存键：`(TextKind 索引, scale.to_bits(), 文本)`。
///
/// P2：键里带 `scale` 的位模式 —— 旧实现 `(u8, String)` 不含 DPI 缩放，换到 125%/150% 屏时
/// 会复用 100% 尺寸的旧遮罩，文字变小且发虚。`to_bits` 让等价 f32 命中同一条目。
pub(crate) type TextCache = HashMap<(u8, u32, String), TextMask>;

/// 菜单 / 托盘文字字体栈（与设置页 `--font` 同源）：拉丁优先 Segoe UI Variable Text，
/// 缺失时退 Segoe UI；中文由 cosmic-text 的脚本回退落到 Microsoft YaHei UI（PingFang SC 是
/// 设置页字体栈里的跨平台项，Windows 通常没有，列在这里只为保持同一顺序）。
const FONT_STACK: [&str; 5] = [
    "Segoe UI Variable Text",
    "Segoe UI",
    "PingFang SC",
    "Microsoft YaHei UI",
    "Microsoft YaHei",
];

/// 全局复用的文字光栅化器。
///
/// `FontSystem::new()` 会扫描并解析全部系统字体（本机实测约 300–400 ms），不能每次建遮罩都建；
/// 遮罩本身另有 [`TextCache`] 缓存，只有新文本 / 新 DPI 才会真正走到这里。
struct TextRaster {
    font_system: FontSystem,
    swash: SwashCache,
    /// 字体栈里第一台机器上实际可用的族名（首次使用时解析一次后缓存）。
    family: Option<String>,
}

impl TextRaster {
    fn global() -> &'static Mutex<Self> {
        static GLOBAL: OnceLock<Mutex<TextRaster>> = OnceLock::new();
        GLOBAL.get_or_init(|| {
            Mutex::new(Self {
                font_system: FontSystem::new(),
                swash: SwashCache::new(),
                family: None,
            })
        })
    }

    /// 字体栈里第一个可用族；全部缺失时落到 Segoe UI（Windows 必有）。
    fn resolved_family(&mut self) -> String {
        if self.family.is_none() {
            let db = self.font_system.db();
            let picked = FONT_STACK
                .iter()
                .find(|name| {
                    db.faces().any(|face| {
                        face.families
                            .iter()
                            .any(|(family, _)| family.eq_ignore_ascii_case(name))
                    })
                })
                .copied()
                .unwrap_or("Segoe UI");
            self.family = Some(picked.to_string());
        }
        self.family.clone().unwrap_or_default()
    }
}

/// 一个字形的光栅化位置（物理像素）：`x`/`y` 是字形原点（对齐到含亚像素 bin 的 `cache_key`）。
struct PlacedGlyph {
    key: CacheKey,
    x: i32,
    y: i32,
}

/// 把一个字形覆盖率按 alpha-over 合入遮罩（字形重叠 / 组合标记时保留覆盖率）。
#[inline]
fn blend_cov(dst: &mut u8, a: u8) {
    let d = u32::from(*dst);
    let s = u32::from(a);
    *dst = (d + s - (d * s + 127) / 255).min(255) as u8;
}

/// 用 cosmic-text + SwashCache 把一段文字光栅化成独立于颜色的 alpha 覆盖率遮罩，
/// 并裁出墨迹包围盒。
///
/// 下一轮 P2 重写（替换 GDI `DrawTextW`）：
/// - 字体栈见 [`FONT_STACK`]，真实字重 400/500/600 由 cosmic-text 选面（含可变字体 wght）；
/// - 字形走 `LayoutGlyph::physical` 的亚像素 bin（不再逐字取整）；
/// - 时间文字（[`TextKind::Time`]）仍走等宽数字槽：同一字体的 `0`–`9` 取最大 advance 作槽宽，
///   数字在槽内居中，冒号等非数字字符用自身 advance（秒数跳变不抖）；
/// - 遮罩缓存键带 `scale`，DPI 变化重建。
fn build_text_mask(text: &str, kind: TextKind, scale: f32) -> TextMask {
    let (px_logical, weight) = kind.spec();
    build_text_mask_with(text, px_logical, weight, kind == TextKind::Time, scale)
}

/// [`build_text_mask`] 的实现体：显式给字号 / 字重 / 是否等宽数字槽（测试可直接控制字重对比）。
fn build_text_mask_with(text: &str, px_logical: f32, weight: u16, tabular: bool, scale: f32) -> TextMask {
    let empty = TextMask {
        w: 0,
        h: 0,
        cov: Vec::new(),
        ink: None,
        stroke_cov: Vec::new(),
        stroke_w: 0,
        stroke_h: 0,
        stroke_r: 0,
    };
    if text.is_empty() || !scale.is_finite() || scale <= 0.0 {
        return empty;
    }
    let px = (px_logical * scale).max(1.0);
    let mut raster = TextRaster::global()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let family = raster.resolved_family();
    let attrs = Attrs::new().family(Family::Name(&family)).weight(Weight(weight));
    let metrics = Metrics::new(px, px * 1.9);

    // 时间等宽数字槽宽：同字体 / 字重 / 字号下 0–9 的最大 advance（已含 DPI 缩放）。
    let digit_slot = if tabular {
        let mut probe = Buffer::new(&mut raster.font_system, metrics);
        probe.set_wrap(Wrap::None);
        probe.set_size(None, None);
        probe.set_text("0123456789", &attrs, Shaping::Advanced, None);
        probe.shape_until_scroll(&mut raster.font_system, false);
        probe
            .layout_runs()
            .flat_map(|run| run.glyphs.iter().map(|g| g.w))
            .fold(0.0f32, f32::max)
    } else {
        0.0
    };

    let mut buffer = Buffer::new(&mut raster.font_system, metrics);
    buffer.set_wrap(Wrap::None);
    buffer.set_size(None, None);
    buffer.set_text(text, &attrs, Shaping::Advanced, None);
    buffer.shape_until_scroll(&mut raster.font_system, false);

    // 先收集字形位置：`layout_runs()` 只借 buffer，之后 raster 的 swash 才能独占可变借用。
    let mut placed: Vec<PlacedGlyph> = Vec::new();
    let mut end_x = 0.0f32;
    for run in buffer.layout_runs() {
        if run.line_i > 0 {
            break; // 菜单 / 托盘文字都是单行；多余行不画
        }
        let line_y = run.line_y.round() as i32;
        let mut pen = 0.0f32;
        for glyph in run.glyphs.iter() {
            let target_x = if tabular {
                let ch = text
                    .get(glyph.start..glyph.end)
                    .and_then(|s| s.chars().next())
                    .unwrap_or(' ');
                let adv = glyph.w.max(0.0);
                if ch.is_ascii_digit() {
                    let slot = digit_slot.max(adv);
                    let x = pen + (slot - adv) * 0.5;
                    pen += slot;
                    x
                } else {
                    let x = pen;
                    pen += adv;
                    x
                }
            } else {
                glyph.x
            };
            let phys = glyph.physical((target_x - glyph.x, 0.0), 1.0);
            placed.push(PlacedGlyph {
                key: phys.cache_key,
                x: phys.x,
                y: line_y + phys.y,
            });
            end_x = end_x.max(target_x + glyph.w);
        }
    }
    if placed.is_empty() {
        return empty;
    }

    let w = (end_x.ceil() as i32 + 16).clamp(4, 4096);
    let h = ((px * 2.0).ceil() as i32 + 8).clamp(8, 512);
    let mut cov = vec![0u8; (w * h) as usize];
    // 拆开两个字段的可变借用（`MutexGuard` 的 DerefMut 不能整体拆借）。
    let TextRaster { font_system, swash, .. } = &mut *raster;
    for glyph in &placed {
        let Some(image) = swash.get_image(font_system, glyph.key) else {
            continue;
        };
        let placement = image.placement;
        let gw = placement.width as i32;
        let gh = placement.height as i32;
        if gw <= 0 || gh <= 0 {
            continue;
        }
        let gx = glyph.x + placement.left;
        let gy = glyph.y - placement.top;
        // `Render::format(Format::Alpha)` 下普通字形为 Mask（每像素 1 字节覆盖率）；
        // 彩色位图（emoji）为 Color（RGBA，取 alpha 通道）。
        let stride = match image.content {
            SwashContent::Color => 4,
            _ => 1,
        };
        for oy in 0..gh {
            let y = gy + oy;
            if y < 0 || y >= h {
                continue;
            }
            for ox in 0..gw {
                let x = gx + ox;
                if x < 0 || x >= w {
                    continue;
                }
                let src = ((oy * gw + ox) * stride) as usize;
                let a = match image.content {
                    SwashContent::Color => image.data.get(src + 3).copied().unwrap_or(0),
                    _ => image.data.get(src).copied().unwrap_or(0),
                };
                if a != 0 {
                    blend_cov(&mut cov[(y * w + x) as usize], a);
                }
            }
        }
    }

    let mut x0 = w;
    let mut y0 = h;
    let mut x1 = 0i32;
    let mut y1 = 0i32;
    for y in 0..h {
        for x in 0..w {
            if cov[(y * w + x) as usize] > 8 {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x + 1);
                y1 = y1.max(y + 1);
            }
        }
    }
    let ink = if x1 > x0 && y1 > y0 {
        Some((x0, y0, x1, y1))
    } else {
        None
    };
    // v2.4：文字描边 —— 按 DPI 缩放把遮罩外扩 1–3 物理像素（150% 下 2px），
    // 供 `blit_coverage` 在字形下方先画一圈黑晕 / 白晕（可读性不靠加厚底板）。
    let stroke_r = ((scale * 2.0).round() as i32).clamp(1, 4);
    let stroke_w = w + 2 * stroke_r;
    let stroke_h = h + 2 * stroke_r;
    let mut stroke_cov = vec![0u8; (stroke_w * stroke_h) as usize];
    for y in 0..h {
        for x in 0..w {
            let c = cov[(y * w + x) as usize];
            if c == 0 {
                continue;
            }
            for dy in -stroke_r..=stroke_r {
                for dx in -stroke_r..=stroke_r {
                    if dx * dx + dy * dy > stroke_r * stroke_r {
                        continue;
                    }
                    let idx = ((y + stroke_r + dy) * stroke_w + (x + stroke_r + dx)) as usize;
                    if c > stroke_cov[idx] {
                        stroke_cov[idx] = c;
                    }
                }
            }
        }
    }
    TextMask {
        w,
        h,
        cov,
        ink,
        stroke_cov,
        stroke_w,
        stroke_h,
        stroke_r,
    }
}

fn get_mask<'a>(cache: &'a mut TextCache, kind: TextKind, text: &str, scale: f32) -> &'a TextMask {
    // P2：缓存键含 scale 位模式（DPI 变化必须重建，不能复用旧尺寸遮罩）。
    let key = (kind.idx(), scale.to_bits(), text.to_string());
    cache.entry(key).or_insert_with(|| build_text_mask(text, kind, scale))
}

#[derive(Clone, Copy)]
pub(crate) enum HAlign {
    /// 让墨迹左缘落在 `x`（逻辑菜单坐标）。
    Left(f32),
    /// 让墨迹右缘落在 `x`。
    Right(f32),
}

/// 墨迹宽度（逻辑 px）。
fn ink_width(cache: &mut TextCache, layout: &Layout, kind: TextKind, text: &str) -> f32 {
    let m = get_mask(cache, kind, text, layout.scale);
    match m.ink {
        Some((x0, _, x1, _)) => (x1 - x0) as f32 / layout.scale,
        None => 0.0,
    }
}

/// 把覆盖率遮罩按亚像素位置叠到像素上（P2：整数落位等价旧 blit；小数落位做双线性采样，
/// 避免取整带来的 0.5px 横向抖动与字距忽宽忽窄）。`tx_f`/`ty_f` 是遮罩左上角的物理像素坐标。
#[allow(clippy::too_many_arguments)]
fn blit_coverage(
    px: &mut [u32],
    layout: &Layout,
    cov: &[u8],
    mw: i32,
    mh: i32,
    tx_f: f32,
    ty_f: f32,
    color: [f32; 3],
    alpha: f32,
) {
    if mw <= 0 || mh <= 0 || alpha <= 0.0 {
        return;
    }
    let tx = tx_f.floor() as i32;
    let ty = ty_f.floor() as i32;
    let fx = tx_f - tx as f32;
    let fy = ty_f - ty as f32;
    let stride = layout.win_w as usize;
    if fx == 0.0 && fy == 0.0 {
        for my in 0..mh {
            let y = ty + my;
            if y < 0 || y >= layout.win_h {
                continue;
            }
            for mx in 0..mw {
                let x = tx + mx;
                if x < 0 || x >= layout.win_w {
                    continue;
                }
                let c = cov[(my * mw + mx) as usize];
                if c != 0 {
                    let i = y as usize * stride + x as usize;
                    px[i] = over_u32(px[i], color, alpha * (c as f32 / 255.0));
                }
            }
        }
        return;
    }
    let sample = |mx: i32, my: i32| -> f32 {
        if mx < 0 || my < 0 || mx >= mw || my >= mh {
            0.0
        } else {
            f32::from(cov[(my * mw + mx) as usize]) / 255.0
        }
    };
    for my in 0..=mh {
        let y = ty + my;
        if y < 0 || y >= layout.win_h {
            continue;
        }
        for mx in 0..=mw {
            let x = tx + mx;
            if x < 0 || x >= layout.win_w {
                continue;
            }
            let top = sample(mx - 1, my - 1) * (1.0 - fx) + sample(mx, my - 1) * fx;
            let bot = sample(mx - 1, my) * (1.0 - fx) + sample(mx, my) * fx;
            let c = top * (1.0 - fy) + bot * fy;
            if c > 0.0 {
                let i = y as usize * stride + x as usize;
                px[i] = over_u32(px[i], color, alpha * c);
            }
        }
    }
}

/// 绘制文字（可带描边）。`outline = Some((颜色, alpha))` 时先在字形下方画一圈膨胀遮罩
/// （v2.4：深色主题黑晕 / 浅色主题白晕），再画正文。
#[allow(clippy::too_many_arguments)]
fn draw_text_ex(
    px: &mut [u32],
    layout: &Layout,
    cache: &mut TextCache,
    kind: TextKind,
    text: &str,
    color: [f32; 3],
    alpha: f32,
    align: HAlign,
    center_y: f32,
    outline: Option<([f32; 3], f32)>,
) {
    if text.is_empty() || alpha <= 0.0 {
        return;
    }
    let s = layout.scale;
    let m = get_mask(cache, kind, text, s);
    let Some((ix0, iy0, ix1, iy1)) = m.ink else { return };
    let cx_px = |v: f32| (v + OFF_X) * s;
    let cy_px = (center_y + OFF_Y) * s;
    let tx_f = match align {
        HAlign::Left(x) => cx_px(x) - ix0 as f32,
        HAlign::Right(x) => cx_px(x) - ix1 as f32,
    };
    let ty_f = cy_px - (iy0 + iy1) as f32 * 0.5;
    if let Some((stroke_color, stroke_alpha)) = outline
        && stroke_alpha > 0.0
        && !m.stroke_cov.is_empty()
    {
        let r = m.stroke_r as f32;
        blit_coverage(
            px,
            layout,
            &m.stroke_cov,
            m.stroke_w,
            m.stroke_h,
            tx_f - r,
            ty_f - r,
            stroke_color,
            stroke_alpha * alpha,
        );
    }
    blit_coverage(px, layout, &m.cov, m.w, m.h, tx_f, ty_f, color, alpha);
}

/// 无描边文字（仅测试用；渲染路径一律用 [`draw_text_ex`] 带主题描边）。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn draw_text(
    px: &mut [u32],
    layout: &Layout,
    cache: &mut TextCache,
    kind: TextKind,
    text: &str,
    color: [f32; 3],
    alpha: f32,
    align: HAlign,
    center_y: f32,
) {
    draw_text_ex(px, layout, cache, kind, text, color, alpha, align, center_y, None);
}

/// 把过长的标题/歌手名裁到 `max_logical` 内并加省略号。
fn fit_text(cache: &mut TextCache, layout: &Layout, kind: TextKind, text: &str, max_logical: f32) -> String {
    if text.is_empty() {
        return String::new();
    }
    if ink_width(cache, layout, kind, text) <= max_logical {
        return text.to_string();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let mut cand: String = chars.iter().collect();
        cand.push('…');
        if ink_width(cache, layout, kind, &cand) <= max_logical {
            return cand;
        }
    }
    "…".to_string()
}

// ===========================================================================
// 图标：光栅化 → 叠色
// ===========================================================================

// 8 个参数都是独立几何/颜色量，拆成结构体只会把调用点变啰嗦；与 `draw_text` 同口径。
#[allow(clippy::too_many_arguments)]
fn blit_icon(
    px: &mut [u32],
    layout: &Layout,
    icon: Icon,
    lx: f32,
    ly: f32,
    size_logical: f32,
    color: [f32; 3],
    alpha: f32,
) {
    if alpha <= 0.0 {
        return;
    }
    let s = layout.scale;
    let mask = icons::rasterize(icon, size_logical * s);
    let x0 = ((lx + OFF_X) * s).round() as i32;
    let y0 = ((ly + OFF_Y) * s).round() as i32;
    let stride = layout.win_w as usize;
    for my in 0..mask.h {
        let y = y0 + my as i32;
        if y < 0 || y >= layout.win_h {
            continue;
        }
        for mx in 0..mask.w {
            let x = x0 + mx as i32;
            if x < 0 || x >= layout.win_w {
                continue;
            }
            let c = mask.cov[my * mask.w + mx];
            if c > 0.003 {
                let i = y as usize * stride + x as usize;
                px[i] = over_u32(px[i], color, alpha * c);
            }
        }
    }
}

// ===========================================================================
// 静态底图：投影 + 面板 + 分隔线 + 封面环 + 主按钮
// ===========================================================================

/// 菜单与托盘共用的面板底图：圆角覆盖率 + 两层柔和投影（仅在面板外）+ 薄染色层（玻璃 / 磨砂）
/// 或不透明实底 + 边框 / 内高光 + 量化。v2.4：不再烘焙任何抓屏底图，透明档只输出染色层 alpha。
fn build_panel_px(layout: &Layout, theme: Theme, effect: Effect, panel_w: f32, panel_h: f32) -> (Vec<u32>, Palette) {
    let s = layout.scale;
    let w = layout.win_w as usize;
    let h = layout.win_h as usize;
    let total = w * h;
    let pal = palette(theme);
    let mut layer: Vec<[f32; 4]> = vec![[0.0; 4]; total];

    // 1) 菜单圆角形状覆盖率（解析 SDF 抗锯齿）。
    let mut shape = vec![0f32; total];
    for y in 0..h {
        for x in 0..w {
            let (lx, ly) = to_logical(layout, x as i32, y as i32);
            let d = rr_sdf(lx, ly, 0.0, 0.0, panel_w, panel_h, 16.0) * s;
            shape[y * w + x] = (0.5 - d).clamp(0.0, 1.0);
        }
    }

    // 2) 两层柔和投影（大而淡 + 小而深），用形状遮罩的箱式模糊近似高斯。
    //    v2.4：投影只留在面板外（乘 `1 - shape`）；否则半透明面板下会透出黑投影，
    //    把薄染色层重新变成一块近不透明的暗板。
    let r1 = ((11.0 * s).round() as usize).max(1);
    let r2 = ((4.0 * s).round() as usize).max(1);
    let dy1 = (9.0 * s).round() as i32;
    let dy2 = (3.0 * s).round() as i32;
    let mut s1 = shape.clone();
    let mut s2 = shape.clone();
    box_blur_scalar(&mut s1, w, h, r1, 3);
    box_blur_scalar(&mut s2, w, h, r2, 3);
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            let a1 = if (y as i32) >= dy1 {
                s1[(y as i32 - dy1) as usize * w + x] * pal.shadow_alpha[0]
            } else {
                0.0
            };
            let a2 = if (y as i32) >= dy2 {
                s2[(y as i32 - dy2) as usize * w + x] * pal.shadow_alpha[1]
            } else {
                0.0
            };
            let outside = 1.0 - shape[i];
            let a = (1.0 - (1.0 - a1) * (1.0 - a2)) * outside;
            if a > 0.001 {
                layer[i] = [pal.shadow[0] * a, pal.shadow[1] * a, pal.shadow[2] * a, a];
            }
        }
    }

    // 3) 菜单表面：玻璃 = 40–48% 染色（实拍 DSH 白底深字窗口后上调到可读区间，仍保持 0px 清晰透出）；
    //    磨砂 = 44–54% 染色（叠在系统模糊底板窗上）；
    //    实底 = 不透明渐变。透明档的染色层直接以 alpha 输出到分层窗，桌面由底板窗实时透出。
    for y in 0..h {
        let (_, ly_menu) = to_logical(layout, 0, y as i32);
        let t = (ly_menu / panel_h).clamp(0.0, 1.0);
        for x in 0..w {
            let cov = shape[y * w + x];
            if cov <= 0.0 {
                continue;
            }
            let (straight, sa) = match effect {
                Effect::Glass => {
                    let tint = lerp3(pal.bg_top, pal.bg_bot, t);
                    let a = pal.bg_top_a + (pal.bg_bot_a - pal.bg_top_a) * t;
                    (tint, a)
                }
                Effect::Frosted => {
                    let tint = lerp3(pal.bg_top, pal.bg_bot, t);
                    let a = pal.frosted_top_a + (pal.frosted_bot_a - pal.frosted_top_a) * t;
                    (tint, a)
                }
                Effect::Solid => (lerp3(pal.solid_top, pal.solid_bot, t), 1.0),
            };
            let src_a = sa * cov;
            let inv = 1.0 - src_a;
            let l = &mut layer[y * w + x];
            l[0] = straight[0] * src_a + l[0] * inv;
            l[1] = straight[1] * src_a + l[1] * inv;
            l[2] = straight[2] * src_a + l[2] * inv;
            l[3] = src_a + l[3] * inv;
        }
    }

    // 4) 1px 边框 + 外圈描边（浅色主题）+ 顶部 1px 内高光。
    for y in 0..h {
        for x in 0..w {
            let (lx, ly) = to_logical(layout, x as i32, y as i32);
            let d = rr_sdf(lx, ly, 0.0, 0.0, panel_w, panel_h, 16.0) * s;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            let cov_in = (0.5 - (d + s)).clamp(0.0, 1.0);
            let band = cov - cov_in;
            let ring = (0.5 - (d - s)).clamp(0.0, 1.0) - cov;
            if cov <= 0.0 && ring <= 0.0 {
                continue;
            }
            let mut l = layer[y * w + x];
            if ring > 0.001 && pal.outer_ring_a > 0.0 {
                l = over_px(l, rgb(26, 34, 52), pal.outer_ring_a * ring);
            }
            if band > 0.002 {
                l = over_px(l, pal.border, pal.border_a * band);
            }
            if cov > 0.0 && ly < 1.0 {
                let a = pal.highlight_a * cov * (1.0 - ly.max(0.0));
                if a > 0.001 {
                    l = over_px(l, [255.0, 255.0, 255.0], a);
                }
            }
            layer[y * w + x] = l;
        }
    }

    (quantize(&layer), pal)
}

pub(crate) fn build_base(layout: &Layout, theme: Theme, effect: Effect) -> Vec<u32> {
    let (mut px, pal) = build_panel_px(layout, theme, effect, MENU_W, MENU_H);

    // v2.2 §7.1：「层级靠留白，不靠描边」——曲目块与 transport 不再画卡片/容器底，
    // 只有分组分隔线保留。
    // 5) 分隔线（3 组 2 条）。
    for divider in layout.dividers {
        fill_rrect(&mut px, layout, divider, 0.0, pal.line, pal.line_a);
    }

    // 6) 封面外侧静态细环。
    paint_cover_ring(&mut px, layout, &pal);

    // 7) 主按钮（中间 / 播放暂停）：投影 + 实底；文字在 render_frame 里。
    paint_primary_button(&mut px, layout, &pal);

    px
}

fn paint_cover_ring(px: &mut [u32], layout: &Layout, pal: &Palette) {
    // v2.2 §5.1：专辑图改成纯方形、无圆形环；这里只保留一圈贴近圆角方形的中性柔光。
    // 不画任何弧段（不再暗示可拖动/进度），环本身与封面一同用圆角方形 SDF。
    let w = layout.win_w as usize;
    let c = layout.cover;
    let r = layout.cover_r_inner;
    let (x0, y0, x1, y1) = px_box(layout, c, 18.0);
    for y in y0..y1 {
        for x in x0..x1 {
            let (lx, ly) = to_logical(layout, x, y);
            let d = rr_sdf(lx, ly, c.x, c.y, c.w, c.h, r);
            let fall = (1.0 - (d.max(0.0) / 18.0)).max(0.0);
            if fall <= 0.0 {
                continue;
            }
            let a = pal.cover_glow_a * fall * fall;
            if a > 0.001 {
                let i = y as usize * w + x as usize;
                px[i] = over_u32(px[i], pal.cover_glow, a);
            }
        }
    }
}

fn paint_primary_button(px: &mut [u32], layout: &Layout, pal: &Palette) {
    let s = layout.scale;
    let w = layout.win_w as usize;
    let btn = layout.buttons[1];
    // v2.2 §5.1：纯色实底 + 圆角 9，不再用渐变。
    let radius = 9.0;

    // 投影：按钮形状 → 模糊 → 下移。
    let (x0, y0, x1, y1) = px_box(layout, btn, 16.0);
    let bw = (x1 - x0).max(1) as usize;
    let bh = (y1 - y0).max(1) as usize;
    let mut mask = vec![0f32; bw * bh];
    for y in 0..bh {
        for x in 0..bw {
            let gx = x0 + x as i32;
            let gy = y0 + y as i32;
            let (lx, ly) = to_logical(layout, gx, gy);
            let d = rr_sdf(lx, ly, btn.x, btn.y, btn.w, btn.h, radius) * s;
            mask[y * bw + x] = (0.5 - d).clamp(0.0, 1.0);
        }
    }
    let mut shadow = mask.clone();
    let r = ((4.0 * s).round() as usize).max(1);
    box_blur_scalar(&mut shadow, bw, bh, r, 3);
    let dy = (if pal.outer_ring_a > 0.0 { 6.0 } else { 5.0 } * s).round() as i32;
    for y in 0..bh {
        for x in 0..bw {
            let a = shadow[y * bw + x] * pal.primary_shadow_a;
            if a > 0.001 {
                let ty = y as i32 + dy;
                if ty < bh as i32 {
                    let gx = (x0 + x as i32) as usize;
                    let gy = (y0 + ty) as usize;
                    if gx < layout.win_w as usize && gy < layout.win_h as usize {
                        let i = gy * w + gx;
                        px[i] = over_u32(px[i], pal.primary_shadow, a);
                    }
                }
            }
        }
    }

    // 纯色实底（top 为 v2.2 的主按钮 token；bot 保留为同值兼容字段）。
    fill_rrect(px, layout, btn, radius, pal.primary_top, 1.0);
}

// ===========================================================================
// 封面（专辑图 / 占位符）
// ===========================================================================

fn sample_bilinear(rgba: &[u8], w: usize, h: usize, sx: f32, sy: f32) -> [f32; 4] {
    let x = sx.clamp(0.0, (w.saturating_sub(1)) as f32);
    let y = sy.clamp(0.0, (h.saturating_sub(1)) as f32);
    let x0 = x.floor() as usize;
    let y0 = y.floor() as usize;
    let x1 = (x0 + 1).min(w.saturating_sub(1));
    let y1 = (y0 + 1).min(h.saturating_sub(1));
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;
    let at = |xx: usize, yy: usize| -> [f32; 4] {
        let i = (yy * w + xx) * 4;
        [
            rgba[i] as f32,
            rgba[i + 1] as f32,
            rgba[i + 2] as f32,
            rgba[i + 3] as f32,
        ]
    };
    let p00 = at(x0, y0);
    let p10 = at(x1, y0);
    let p01 = at(x0, y1);
    let p11 = at(x1, y1);
    let mut out = [0f32; 4];
    for c in 0..4 {
        let top = p00[c] + (p10[c] - p00[c]) * fx;
        let bot = p01[c] + (p11[c] - p01[c]) * fx;
        out[c] = top + (bot - top) * fy;
    }
    out
}

fn paint_cover(px: &mut [u32], layout: &Layout, model: &MenuModel, pal: &Palette) {
    let s = layout.scale;
    let w = layout.win_w as usize;
    let c = layout.cover;
    let rr = layout.cover_r_inner;
    let art = model
        .artwork
        .as_ref()
        .filter(|a| a.width > 0 && a.height > 0 && a.rgba.len() == (a.width as usize) * (a.height as usize) * 4);
    let (x0, y0, x1, y1) = px_box(layout, c, 2.0);
    for y in y0..y1 {
        for x in x0..x1 {
            let (lx, ly) = to_logical(layout, x, y);
            // v2.2 §5.1：方形专辑图（圆角 9），用圆角方形 SDF 抗锯齿裁切，不再圆形裁切。
            let cov = (0.5 - rr_sdf(lx, ly, c.x, c.y, c.w, c.h, rr) * s).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            let i = y as usize * w + x as usize;
            if let Some(a) = art {
                let u = ((lx - c.x) / c.w).clamp(0.0, 1.0);
                let v = ((ly - c.y) / c.h).clamp(0.0, 1.0);
                let side = a.width.min(a.height) as f32;
                let ox = (a.width as f32 - side) * 0.5;
                let oy = (a.height as f32 - side) * 0.5;
                let sx = ox + u * side - 0.5;
                let sy = oy + v * side - 0.5;
                let c = sample_bilinear(&a.rgba, a.width as usize, a.height as usize, sx, sy);
                px[i] = over_u32(px[i], [c[0], c[1], c[2]], cov * (c[3] / 255.0));
            } else {
                // v2.2 §4.3 的暖→紫渐变占位图。
                let u = ((lx - c.x) / c.w).clamp(0.0, 1.0);
                let v = ((ly - c.y) / c.h).clamp(0.0, 1.0);
                let stops = [
                    (0.0, rgb(255, 210, 140)),
                    (0.35, rgb(255, 145, 130)),
                    (0.68, rgb(141, 134, 255)),
                    (1.0, rgb(51, 68, 127)),
                ];
                let col = lerp_stops(&stops, ((u + v) * 0.5).clamp(0.0, 1.0));
                px[i] = over_u32(px[i], col, cov);
            }
        }
    }
    // 专辑图内 1px 微高光；封面下缘的柔光已由 paint_cover_ring 处理。
    stroke_rrect(px, layout, c, rr, pal.ring_rest, pal.ring_rest_a, 1.0);
    if art.is_none() {
        blit_icon(
            px,
            layout,
            Icon::Note,
            c.x + c.w * 0.5 - 12.0,
            c.y + c.h * 0.5 - 12.0,
            24.0,
            [255.0, 255.0, 255.0],
            0.82,
        );
    }
}

// ===========================================================================
// 整帧合成
// ===========================================================================

/// 进度条已播填充（逻辑坐标；v2.1 §4.4 无滑块把手，按真实 position/duration 比例）。
fn progress_fill_width(track_w: f32, frac: f32) -> f32 {
    if !frac.is_finite() {
        return 0.0;
    }
    track_w * frac.clamp(0.0, 1.0)
}

fn paint_progress(px: &mut [u32], layout: &Layout, frac: f32, color: [f32; 3]) {
    let s = layout.scale;
    let w = layout.win_w as usize;
    let tr = layout.track;
    let fill_w = progress_fill_width(tr.w, frac);
    if fill_w > 0.0 {
        let rad = (tr.h * 0.5).min(fill_w * 0.5);
        let r = FRect {
            x: tr.x,
            y: tr.y,
            w: fill_w,
            h: tr.h,
        };
        let (x0, y0, x1, y1) = px_box(layout, r, 1.0);
        for y in y0..y1 {
            for x in x0..x1 {
                let (lx, ly) = to_logical(layout, x, y);
                let d = rr_sdf(lx, ly, r.x, r.y, r.w, r.h, rad) * s;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let i = y as usize * w + x as usize;
                    px[i] = over_u32(px[i], color, cov);
                }
            }
        }
    }
}

/// `MenuModel::position_ms` / `duration_ms` → `"mm:ss"`（≥1 小时为 `"h:mm:ss"`）。
pub(crate) fn format_time(ms: u64) -> String {
    let total = ms / 1000;
    let s = total % 60;
    let m = (total / 60) % 60;
    let h = total / 3600;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// 播放按钮数量（[`super::ACTIONS`] 前 3 项对应三键）。
const BUTTON_COUNT: usize = 3;

/// 查找动作在 [`super::ACTIONS`] 中的下标（与命中热区 / 绘制行共用唯一权威顺序）。
fn action_index(action: super::GlassMenuAction) -> usize {
    super::ACTIONS
        .iter()
        .position(|a| *a == action)
        .unwrap_or(super::ACTIONS.len() - 1)
}

/// 取某一项的可点击矩形（前 3 项是播放按钮；其余按 [`super::ACTIONS`] 映射到操作行）。
pub(crate) fn item_rect(layout: &Layout, index: usize) -> FRect {
    if index < BUTTON_COUNT {
        layout.buttons[index]
    } else if let Some(row) = layout.rows.get(index - BUTTON_COUNT) {
        *row
    } else {
        FRect::default()
    }
}

/// 把当前状态画完整一帧（窗口尺寸的预乘 BGRA）。
pub(crate) fn render_frame(s: &mut MenuSession) -> Vec<u32> {
    let layout = s.layout;
    let theme = s.theme;
    let pal = palette(theme);
    let mut px = s.base.clone();
    let model = s.model.clone();
    let pressed = s.pressed;
    let focus = s.focus;
    let active = s.active_row();
    let ring_visible = s.ring_visible();

    // 1) 主按钮的悬停/按下只叠一层轻微明暗；次级按钮在下面的按钮循环里画整按钮悬停底。
    if model.enabled(1) {
        if pressed == Some(1) {
            fill_rrect(
                &mut px,
                &layout,
                layout.buttons[1],
                9.0,
                pal.primary_pressed_overlay,
                pal.primary_pressed_a,
            );
        } else if active == Some(1) {
            fill_rrect(
                &mut px,
                &layout,
                layout.buttons[1],
                9.0,
                pal.primary_hover_overlay,
                pal.primary_hover_a,
            );
        }
    }

    // 2) 操作行的悬停/按下底色（唯一 active_row，全菜单只亮一行）。
    let danger_idx = action_index(super::GlassMenuAction::Quit);
    for r in 0..layout.rows.len() {
        let idx = BUTTON_COUNT + r;
        let is_danger = idx == danger_idx;
        let is_hover = active == Some(idx);
        let is_press = pressed == Some(idx);
        if is_hover || is_press {
            let (col, a0) = if is_danger {
                (pal.danger_bg, pal.danger_bg_a)
            } else {
                (pal.row_hover, pal.row_hover_a)
            };
            let a = if is_press && !is_danger {
                (a0 * pal.row_press_scale).min(0.6)
            } else {
                a0
            };
            fill_rrect(&mut px, &layout, layout.rows[r], 8.0, col, a);
        }
    }

    // 3) 封面。
    paint_cover(&mut px, &layout, &model, &pal);

    // 4) 曲目块：v2.2 §5.1 —— 无 eyebrow、声波条和「热键开」；文字统一左缘 70、宽 212。
    let cache = &mut s.text_cache;
    let title = if model.title.trim().is_empty() {
        if model.has_session {
            "未知曲目"
        } else {
            "暂无播放"
        }
        .to_string()
    } else {
        model.title.clone()
    };
    let title = fit_text(cache, &layout, TextKind::Title, &title, 212.0);
    draw_text_ex(
        &mut px,
        &layout,
        cache,
        TextKind::Title,
        &title,
        pal.text,
        1.0,
        HAlign::Left(70.0),
        24.8,
        Some((pal.text_stroke, pal.text_stroke_a)),
    );

    let artist = if model.artist.trim().is_empty() {
        if model.has_session { "未知艺术家" } else { "" }.to_string()
    } else {
        model.artist.clone()
    };
    if !artist.is_empty() {
        let artist = fit_text(cache, &layout, TextKind::Sub, &artist, 212.0);
        draw_text_ex(
            &mut px,
            &layout,
            cache,
            TextKind::Sub,
            &artist,
            pal.text2,
            1.0,
            HAlign::Left(70.0),
            41.6,
            Some((pal.text_stroke, pal.text_stroke_a)),
        );
    }

    // 进度行：x70..282，3px 高；时间不再放在封面两侧。
    let frac = if model.has_session { model.progress() } else { 0.0 };
    fill_rrect(
        &mut px,
        &layout,
        layout.track,
        layout.track.h * 0.5,
        pal.progress_rest,
        pal.progress_rest_a,
    );
    paint_progress(&mut px, &layout, frac, pal.accent);
    let left_time = if model.has_session {
        format_time(model.position_ms)
    } else {
        "00:00".to_string()
    };
    let right_time = if model.has_session && model.has_duration {
        format_time(model.duration_ms)
    } else {
        "00:00".to_string()
    };
    draw_text_ex(
        &mut px,
        &layout,
        cache,
        TextKind::Time,
        &left_time,
        pal.text3,
        1.0,
        HAlign::Left(70.0),
        70.5,
        Some((pal.text_stroke, pal.text_stroke_a)),
    );
    draw_text_ex(
        &mut px,
        &layout,
        cache,
        TextKind::Time,
        &right_time,
        pal.text3,
        1.0,
        HAlign::Right(282.0),
        70.5,
        Some((pal.text_stroke, pal.text_stroke_a)),
    );

    // 5) 播放控制按钮：14px 图标 + 5px 间距 + 文字；次级按钮整按钮悬停底（r9）。
    for i in 0..layout.buttons.len() {
        let btn = layout.buttons[i];
        let enabled = model.enabled(i);
        let a = if enabled { 1.0 } else { 0.36 };
        let (icon_color, label_kind, label_color) = if i == 1 {
            (pal.primary_text, TextKind::Primary, pal.primary_text)
        } else {
            (pal.transport_text, TextKind::Button, pal.transport_text)
        };
        let label = model.label(i);
        let lw = ink_width(cache, &layout, label_kind, &label);
        let group_w = 14.0 + 5.0 + lw;
        let start_x = btn.x + (btn.w - group_w) * 0.5;
        let cy = btn.y + btn.h * 0.5;
        if i != 1 && enabled {
            let is_hover = active == Some(i);
            let is_press = pressed == Some(i);
            if is_hover || is_press {
                let a = if is_press {
                    (pal.row_hover_a * pal.row_press_scale).min(0.5)
                } else {
                    pal.row_hover_a
                };
                fill_rrect(&mut px, &layout, btn, 9.0, pal.row_hover, a);
            }
        }
        let icon = Icon::for_item(i, model.playing);
        blit_icon(&mut px, &layout, icon, start_x, cy - 7.0, 14.0, icon_color, a);
        // 主按钮蓝底实色：深色文字不加描边；其余按钮文字带主题描边。
        let outline = if i == 1 {
            None
        } else {
            Some((pal.text_stroke, pal.text_stroke_a))
        };
        draw_text_ex(
            &mut px,
            &layout,
            cache,
            label_kind,
            &label,
            label_color,
            a,
            HAlign::Left(start_x + 19.0),
            cy,
            outline,
        );
    }

    // 6) 操作行：图标槽 18、图标 16、标签距图标槽 10（x=row.x+38）；危险行常态危险色。
    let hide_idx = action_index(super::GlassMenuAction::HideMediaBar);
    for r in 0..layout.rows.len() {
        let idx = BUTTON_COUNT + r;
        let row = layout.rows[r];
        let is_danger = idx == danger_idx;
        let icon_color = if is_danger { pal.danger } else { pal.icon };
        let text_color = if is_danger { pal.danger } else { pal.text };
        let icon = Icon::for_item(idx, model.playing);
        blit_icon(&mut px, &layout, icon, row.x + 11.0, row.y + 9.0, 16.0, icon_color, 1.0);
        let label = model.label(idx);
        draw_text_ex(
            &mut px,
            &layout,
            cache,
            TextKind::Row,
            &label,
            text_color,
            1.0,
            HAlign::Left(row.x + 38.0),
            row.y + row.h * 0.5,
            Some((pal.text_stroke, pal.text_stroke_a)),
        );
        if idx == hide_idx && model.hotkeys_enabled {
            draw_text_ex(
                &mut px,
                &layout,
                cache,
                TextKind::Hint,
                "Ctrl+Alt+H",
                pal.text3,
                0.95,
                HAlign::Right(row.x + row.w - 10.0),
                row.y + row.h * 0.5,
                Some((pal.text_stroke, pal.text_stroke_a)),
            );
        }
    }

    // 7) 可见焦点环：v2.2 §5.3 内环 2px，按钮圆角 9 / 行圆角 8，不向外扩。
    //    v2.4：先在内侧画 4px 主题描边晕，再叠 2px 焦点环——薄染色面板在任何壁纸上
    //    都能保证焦点环与相邻像素 ≥3:1。
    if ring_visible
        && let Some(f) = focus
        && f < super::ACTIONS.len()
        && model.enabled(f)
    {
        let r = item_rect(&layout, f);
        let base_rad = if f < BUTTON_COUNT { 9.0 } else { 8.0 };
        stroke_rrect(&mut px, &layout, r, base_rad, pal.text_stroke, pal.text_stroke_a, 4.0);
        stroke_rrect(&mut px, &layout, r, base_rad, pal.focus, 0.95, 2.0);
    }

    px
}

// ===========================================================================
// 批次 11：托盘菜单绘制（tray-menu-*.html）
// ===========================================================================

/// 托盘菜单可变绘制状态（字段与右键菜单 `MenuSession` 同义，模型换为 [`TrayMenuModel`]）。
pub(crate) struct TrayPaintState {
    pub layout: Layout,
    pub theme: Theme,
    pub base: Vec<u32>,
    pub model: crate::tray_menu::TrayMenuModel,
    pub text_cache: TextCache,
    pub hover: Option<usize>,
    pub pressed: Option<usize>,
    pub focus: Option<usize>,
    pub focus_visible: bool,
    pub last_input: super::ActiveInput,
}

impl TrayPaintState {
    pub(crate) fn active_row(&self) -> Option<usize> {
        if self.last_input == super::ActiveInput::Mouse {
            self.hover
        } else {
            self.focus
        }
    }

    pub(crate) fn ring_visible(&self) -> bool {
        self.focus_visible && self.last_input == super::ActiveInput::Keyboard
    }
}

/// 托盘菜单静态底图：投影 + 圆角面板（玻璃或实底）+ 描边/高光 + 4 条分隔线。
pub(crate) fn build_tray_base(layout: &Layout, theme: Theme, effect: Effect) -> Vec<u32> {
    let (mut px, pal) = build_panel_px(layout, theme, effect, super::TRAY_MENU_W, super::TRAY_MENU_H);
    for div in layout.tray_dividers {
        fill_rrect(&mut px, layout, div, 0.0, pal.line, pal.line_a);
    }
    px
}

fn paint_rounded_rgba(px: &mut [u32], layout: &Layout, r: FRect, radius: f32, rgba: &[u8], w: usize, h: usize) {
    if w == 0 || h == 0 || rgba.len() < w * h * 4 {
        return;
    }
    let s = layout.scale;
    let (x0, y0, x1, y1) = px_box(layout, r, 1.0);
    for y in y0..y1 {
        for x in x0..x1 {
            let (lx, ly) = to_logical(layout, x, y);
            let d = rr_sdf(lx, ly, r.x, r.y, r.w, r.h, radius) * s;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            let sx = ((lx - r.x) / r.w) * (w.saturating_sub(1)) as f32;
            let sy = ((ly - r.y) / r.h) * (h.saturating_sub(1)) as f32;
            let c = sample_bilinear(rgba, w, h, sx, sy);
            let a = (c[3] / 255.0) * cov;
            if a > 0.001 {
                let i = y as usize * layout.win_w as usize + x as usize;
                px[i] = over_u32(px[i], [c[0], c[1], c[2]], a);
            }
        }
    }
}

fn paint_fallback_app_icon(px: &mut [u32], layout: &Layout, box_rect: FRect) {
    fill_rrect(px, layout, box_rect, 7.0, rgb(42, 42, 48), 1.0);
    let k = box_rect.w / 32.0;
    for (bx, top, bottom) in [(7.0f32, 12.0f32, 22.0f32), (14.0, 8.0, 24.0), (21.0, 14.0, 20.0)] {
        let bar = FRect {
            x: box_rect.x + bx * k,
            y: box_rect.y + top * k,
            w: 3.0 * k,
            h: (bottom - top) * k,
        };
        fill_rrect(px, layout, bar, 0.8, rgb(232, 232, 236), 1.0);
    }
}

/// 把托盘菜单当前状态画完整一帧（窗口尺寸预乘 BGRA）。
pub(crate) fn render_tray_frame(s: &mut TrayPaintState) -> Vec<u32> {
    let layout = s.layout;
    let pal = palette(s.theme);
    let mut px = s.base.clone();
    let model = s.model.clone();
    let pressed = s.pressed;
    let focus = s.focus;
    let active = s.active_row();
    let ring_visible = s.ring_visible();

    // 1) 行悬停 / 按下底色：v2.2 §5.1 圆角 8（危险行保留 danger_bg）。
    for (i, r) in layout.tray_rows.iter().enumerate() {
        let is_danger = i == 5;
        let is_hover = active == Some(i);
        let is_press = pressed == Some(i);
        if is_hover || is_press {
            let (col, a0) = if is_danger {
                (pal.danger_bg, pal.danger_bg_a)
            } else {
                (pal.row_hover, pal.row_hover_a)
            };
            let a = if is_press && !is_danger {
                (a0 * pal.row_press_scale).min(0.6)
            } else {
                a0
            };
            fill_rrect(&mut px, &layout, *r, 8.0, col, a);
        }
    }

    // 2) 头部：24px 应用图标（x12,y12），Meowody（x44），版本（x44）；状态右缘 282。
    let icon_rect = FRect {
        x: 12.0,
        y: 12.0,
        w: 24.0,
        h: 24.0,
    };
    fill_rrect(
        &mut px,
        &layout,
        FRect {
            x: 12.0,
            y: 14.5,
            w: 24.0,
            h: 24.0,
        },
        7.0,
        [0.0, 0.0, 0.0],
        0.22,
    );
    match model.app_icon.as_ref() {
        Some(art) if art.rgba.len() == (art.width as usize) * (art.height as usize) * 4 => {
            paint_rounded_rgba(
                &mut px,
                &layout,
                icon_rect,
                7.0,
                &art.rgba,
                art.width as usize,
                art.height as usize,
            );
        }
        _ => paint_fallback_app_icon(&mut px, &layout, icon_rect),
    }
    let cache = &mut s.text_cache;
    draw_text_ex(
        &mut px,
        &layout,
        cache,
        TextKind::TrayTitle,
        "Meowody",
        pal.text,
        1.0,
        HAlign::Left(44.0),
        20.0,
        Some((pal.text_stroke, pal.text_stroke_a)),
    );
    let ver = format!("版本 {}", model.version);
    draw_text_ex(
        &mut px,
        &layout,
        cache,
        TextKind::TraySub,
        &ver,
        pal.text3,
        1.0,
        HAlign::Left(44.0),
        33.0,
        Some((pal.text_stroke, pal.text_stroke_a)),
    );

    let status_text = if model.visible {
        "媒体条显示中"
    } else {
        "媒体条已隐藏"
    };
    // `.menu-head.is-hidden` 只把状态点换成 text3 并去掉光晕；文案仍继承 --text-2。
    let status_color = pal.text2;
    let tw = ink_width(cache, &layout, TextKind::TrayLive, status_text);
    let total_w = 6.0 + 6.0 + tw;
    let start_x = (282.0 - total_w).max(150.0);
    let dot_cx = start_x + 3.0;
    if model.visible {
        // 6px 绿点 + 6px 间距 + 11.5px 状态；绿点带 2px 柔光，不用整个色块。
        let green = rgb(48, 193, 90);
        fill_circle(&mut px, &layout, dot_cx, 24.0, 5.0, green, 0.16);
        fill_circle(&mut px, &layout, dot_cx, 24.0, 3.0, green, 1.0);
    } else {
        fill_circle(&mut px, &layout, dot_cx, 24.0, 3.0, pal.text3, 0.85);
    }
    draw_text_ex(
        &mut px,
        &layout,
        cache,
        TextKind::TrayLive,
        status_text,
        status_color,
        1.0,
        HAlign::Left(start_x + 12.0),
        24.0,
        Some((pal.text_stroke, pal.text_stroke_a)),
    );

    // 3) 六行：第 0 行「显示媒体条」只有选中的 16px accent_soft 勾，无方框/色块；
    //    其余图标 16px、槽 18、标签 x=row.x+38；退出按托盘稿常态即危险色。
    let row_icons = [
        Icon::Check,
        Icon::Settings,
        Icon::Info,
        Icon::Activity,
        Icon::Folder,
        Icon::Power,
    ];
    for (i, row) in layout.tray_rows.iter().enumerate() {
        let is_danger = i == 5;
        let icon_color = if is_danger { pal.danger } else { pal.icon };
        let text_color = if is_danger { pal.danger } else { pal.text };
        if i == 0 {
            if model.visible {
                blit_icon(
                    &mut px,
                    &layout,
                    row_icons[0],
                    row.x + 11.0,
                    row.y + 9.0,
                    16.0,
                    pal.accent_soft,
                    1.0,
                );
            }
        } else {
            blit_icon(
                &mut px,
                &layout,
                row_icons[i],
                row.x + 11.0,
                row.y + 9.0,
                16.0,
                icon_color,
                1.0,
            );
        }
        let label = tray_row_label(i);
        draw_text_ex(
            &mut px,
            &layout,
            cache,
            TextKind::Row,
            label,
            text_color,
            1.0,
            HAlign::Left(row.x + 38.0),
            row.y + row.h * 0.5,
            Some((pal.text_stroke, pal.text_stroke_a)),
        );
    }

    // 4) 可见焦点环：v2.2 内环 2px、圆角 8。
    if ring_visible
        && let Some(f) = focus
        && f < 6
    {
        let r = layout.tray_rows[f];
        stroke_rrect(&mut px, &layout, r, 8.0, pal.text_stroke, pal.text_stroke_a, 4.0);
        stroke_rrect(&mut px, &layout, r, 8.0, pal.focus, 0.95, 2.0);
    }

    px
}

/// 托盘菜单行标签与 `TRAY_ACTIONS` 同序（第 0 行即 ToggleVisible，不是额外插入的行）。
fn tray_row_label(i: usize) -> &'static str {
    crate::tray_menu::TRAY_ACTIONS[i].label()
}

// ===========================================================================
// 呈现：UpdateLayeredWindow
// ===========================================================================

pub(crate) fn present_layered(hwnd: HWND, pos: Option<(i32, i32)>, w: i32, h: i32, pixels: &[u32]) -> bool {
    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            bmiColors: [Default::default()],
        };
        let mut bits: *mut c_void = null_mut();
        let hbmp = match CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(b) => b,
            Err(_) => return false,
        };
        if bits.is_null() || pixels.len() < (w * h) as usize {
            let _ = DeleteObject(HGDIOBJ(hbmp.0));
            return false;
        }
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u32, (w * h) as usize);
        let mem = CreateCompatibleDC(None);
        let old = SelectObject(mem, HGDIOBJ(hbmp.0));
        let size = SIZE { cx: w, cy: h };
        let src = POINT { x: 0, y: 0 };
        let dst = pos.map(|(x, y)| POINT { x, y });
        let blend = windows::Win32::Graphics::Gdi::BLENDFUNCTION {
            BlendOp: windows::Win32::Graphics::Gdi::AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: windows::Win32::Graphics::Gdi::AC_SRC_ALPHA as u8,
        };
        let ok = UpdateLayeredWindow(
            hwnd,
            None,
            dst.as_ref().map(|p| p as *const POINT),
            Some(&size),
            Some(mem),
            Some(&src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        )
        .is_ok();
        SelectObject(mem, old);
        let _ = DeleteObject(HGDIOBJ(hbmp.0));
        let _ = DeleteDC(mem);
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounded_rect_coverage_is_antialiased() {
        // 圆角外侧一角：覆盖率应在 (0,1) 之间（边缘 1px 抗锯齿）。
        let cov_out = (0.5 - rr_sdf(0.1, 0.1, 0.0, 0.0, 10.0, 10.0, 3.0)).clamp(0.0, 1.0);
        let cov_center = (0.5 - rr_sdf(5.0, 5.0, 0.0, 0.0, 10.0, 10.0, 3.0)).clamp(0.0, 1.0);
        let cov_far = (0.5 - rr_sdf(20.0, 20.0, 0.0, 0.0, 10.0, 10.0, 3.0)).clamp(0.0, 1.0);
        assert_eq!(cov_center, 1.0);
        assert_eq!(cov_far, 0.0);
        assert!(cov_out < 1.0 || cov_out == 0.0);
        // 边中点恰好在边界内侧 0.05 处 → 覆盖率应超过 0.5。
        let cov_edge = (0.5 - rr_sdf(5.0, 0.05, 0.0, 0.0, 10.0, 10.0, 3.0)).clamp(0.0, 1.0);
        assert!(cov_edge > 0.5, "cov_edge={cov_edge}");
    }

    #[test]
    fn box_blur_conserves_constant_field() {
        let (w, h) = (32usize, 24usize);
        let mut buf = vec![7.5f32; w * h];
        box_blur_scalar(&mut buf, w, h, 5, 2);
        for v in &buf {
            assert!((v - 7.5).abs() < 1e-4);
        }
        // 单点脉冲的能量应守恒。
        let mut buf = vec![0f32; w * h];
        buf[12 * w + 16] = 1.0;
        let sum0: f32 = buf.iter().sum();
        box_blur_scalar(&mut buf, w, h, 3, 2);
        let sum1: f32 = buf.iter().sum();
        assert!((sum0 - sum1).abs() < 1e-3, "sum {sum0} → {sum1}");
    }

    #[test]
    fn over_u32_premultiplies_correctly() {
        // 全透明底上叠 50% 白：A=128, R=G=B=128（预乘）。
        let p = over_u32(0, [255.0, 255.0, 255.0], 0.5);
        let a = (p >> 24) & 0xff;
        let r = (p >> 16) & 0xff;
        assert!((a as i32 - 128).abs() <= 1, "a={a}");
        assert!((r as i32 - 128).abs() <= 1, "r={r}");
        // 不透明底上叠不透明色 → 完全替换。
        let base = (255u32 << 24) | (10 << 16) | (20 << 8) | 30;
        let p = over_u32(base, [1.0, 2.0, 3.0], 1.0);
        assert_eq!(p, (255u32 << 24) | (1 << 16) | (2 << 8) | 3);
    }

    #[test]
    fn format_time_is_mm_ss_and_hh_mm_ss() {
        assert_eq!(format_time(0), "00:00");
        assert_eq!(format_time(138_000), "02:18");
        assert_eq!(format_time(272_400), "04:32");
        assert_eq!(format_time(59_999), "00:59");
        assert_eq!(format_time(3_600_000), "1:00:00");
        assert_eq!(format_time(3_723_000), "1:02:03");
    }

    #[test]
    fn palette_v22_tokens_match_menu_css_after_wcag_tuning() {
        // v2.2 §7.4 的色相/明度全部落地；面板透明度与 danger 色彩按同节“以测试实测为准微调”
        // 调回既有三种背板 WCAG 门禁可通过的范围（原 .66/.70 与 .72/.76 会在反色背板上低于 4.5）。
        let dark = palette(Theme::Dark);
        assert_eq!(dark.text, rgb(245, 245, 247));
        assert_eq!(dark.text2, rgb(188, 190, 198));
        assert_eq!(dark.text3, rgb(170, 173, 184));
        assert_eq!(dark.bg_top, rgb(34, 34, 38));
        assert_eq!(dark.bg_bot, rgb(28, 28, 32));
        assert_eq!((dark.bg_top_a, dark.bg_bot_a), (0.26, 0.28));
        assert_eq!((dark.frosted_top_a, dark.frosted_bot_a), (0.30, 0.34));
        assert_eq!(dark.text_stroke, rgb(0, 0, 0));
        assert_eq!(dark.text_stroke_a, 0.84);
        // 用户明确不要白边：深色面板的白色描边与顶部白色高光也归零。
        assert_eq!(dark.border_a, 0.0);
        assert_eq!(dark.highlight_a, 0.0);
        assert_eq!(dark.line, rgb(255, 255, 255));
        assert_eq!(dark.line_a, 0.24);
        assert_eq!(dark.row_hover, rgb(255, 255, 255));
        assert_eq!(dark.row_hover_a, 0.14);
        assert_eq!(dark.icon, rgb(188, 190, 198));
        assert_eq!(dark.accent_soft, rgb(90, 176, 255));
        assert_eq!(dark.accent, rgb(10, 132, 255));
        assert_eq!(dark.danger, rgb(255, 120, 110));
        assert_eq!(dark.danger_bg, rgb(255, 69, 58));
        assert_eq!(dark.danger_bg_a, 0.14);
        assert_eq!(dark.focus, rgb(141, 196, 255));
        assert_eq!(dark.primary_top, dark.primary_bot);
        assert_eq!(dark.primary_top, rgb(10, 132, 255));
        assert_eq!(dark.primary_text, rgb(6, 18, 31));
        assert_eq!(dark.primary_hover_overlay, rgb(255, 255, 255));
        assert_eq!(dark.primary_hover_a, 0.10);
        assert_eq!(dark.primary_pressed_overlay, rgb(0, 0, 0));
        assert_eq!(dark.primary_pressed_a, 0.12);
        assert_eq!(dark.primary_shadow_a, 0.24);
        assert_eq!(dark.primary_shadow, rgb(0, 0, 0));

        let light = palette(Theme::Light);
        assert_eq!(light.text, rgb(29, 29, 31));
        assert_eq!(light.text2, rgb(100, 105, 114));
        assert_eq!(light.text3, rgb(98, 103, 113));
        assert_eq!(light.bg_top, rgb(250, 250, 252));
        assert_eq!(light.bg_bot, rgb(247, 247, 249));
        assert_eq!((light.bg_top_a, light.bg_bot_a), (0.32, 0.34));
        assert_eq!((light.frosted_top_a, light.frosted_bot_a), (0.36, 0.40));
        assert_eq!(light.text_stroke, rgb(255, 255, 255));
        assert_eq!(light.text_stroke_a, 0.0);
        assert_eq!(light.highlight_a, 0.0);
        assert_eq!(light.line, rgb(60, 60, 67));
        assert_eq!(light.line_a, 0.22);
        assert_eq!(light.row_hover, rgb(60, 60, 67));
        assert_eq!(light.row_hover_a, 0.10);
        assert_eq!(light.icon, rgb(100, 105, 114));
        assert_eq!(light.accent_soft, rgb(0, 102, 204));
        assert_eq!(light.accent, rgb(0, 122, 255));
        assert_eq!(light.danger, rgb(190, 15, 25));
        assert_eq!(light.danger_bg_a, 0.14);
        assert_eq!(light.focus, rgb(0, 102, 204));
        assert_eq!(light.primary_top, light.primary_bot);
        assert_eq!(light.primary_top, rgb(0, 104, 224));
        assert_eq!(light.primary_text, rgb(255, 255, 255));
        assert_eq!(light.primary_hover_overlay, rgb(255, 255, 255));
        assert_eq!(light.primary_hover_a, 0.08);
        assert_eq!(light.primary_pressed_overlay, rgb(0, 0, 0));
        assert_eq!(light.primary_pressed_a, 0.12);
        assert_eq!(light.primary_shadow_a, 0.16);
        assert_eq!(light.primary_shadow, rgb(0, 0, 0));
        assert!((light.row_press_scale - 2.1).abs() < 1e-6);
        assert!(light.outer_ring_a > 0.0);
        // v2.4：菜单不再抓屏 / 烘焙模糊（模糊由兄弟底板窗实时提供）；
        // 染色层：玻璃 26–34%、磨砂 30–40%（用户反馈后再次下调），不透明档实色。
        for pal in [&dark, &light] {
            assert!(pal.bg_top_a >= 0.26 && pal.bg_top_a <= 0.34);
            assert!(pal.bg_bot_a >= 0.26 && pal.bg_bot_a <= 0.34);
            assert!(pal.frosted_top_a >= 0.30 && pal.frosted_top_a <= 0.40);
            assert!(pal.frosted_bot_a >= 0.30 && pal.frosted_bot_a <= 0.40);
        }
        assert!(dark.text_stroke_a >= 0.75, "深色主题保留黑色文字描边");
        assert_eq!(light.text_stroke_a, 0.0, "浅色主题不再使用白色文字描边");
    }

    /// v2.4 可读性门禁：薄染色面板（玻璃 / 磨砂 / 实底）+ 主题描边晕。
    ///
    /// 面板透明度降到 10–34% 后，单看正文对面板底色在很多壁纸上必然低于 4.5；真实渲染路径是
    /// 「先画字形外扩一圈主题晕，再画正文」，所以这里按实际合成顺序测：正文对晕 ≥ 4.5，
    /// hover / pressed / danger 行同理；焦点环按「4px 内侧晕 → 2px 环」测相邻对比 ≥ 3.0；
    /// 主按钮（不透明蓝底、无晕）文字仍 ≥ 4.5。背板覆盖深色、中灰、浅色、纯黑、纯白五种最坏情况。
    #[test]
    fn v21_menu_text_tokens_meet_wcag_on_three_backdrops() {
        fn rel_lum(c: [f32; 3]) -> f32 {
            let lin = |v: f32| {
                let s = (v / 255.0).clamp(0.0, 1.0);
                if s <= 0.04045 {
                    s / 12.92
                } else {
                    ((s + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2])
        }
        fn cr(a: [f32; 3], b: [f32; 3]) -> f32 {
            let (l1, l2) = (rel_lum(a), rel_lum(b));
            let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
            (hi + 0.05) / (lo + 0.05)
        }
        fn over(bg: [f32; 3], fg: [f32; 3], a: f32) -> [f32; 3] {
            [
                fg[0] * a + bg[0] * (1.0 - a),
                fg[1] * a + bg[1] * (1.0 - a),
                fg[2] * a + bg[2] * (1.0 - a),
            ]
        }
        let backdrops = [
            [20.0, 26.0, 38.0],
            [128.0, 128.0, 128.0],
            [245.0, 248.0, 252.0],
            [0.0, 0.0, 0.0],
            [255.0, 255.0, 255.0],
        ];
        for theme in [Theme::Dark] {
            let pal = palette(theme);
            for bd in backdrops {
                let glass = over(
                    bd,
                    lerp3(pal.bg_top, pal.bg_bot, 0.5),
                    (pal.bg_top_a + pal.bg_bot_a) * 0.5,
                );
                let frosted = over(
                    bd,
                    lerp3(pal.bg_top, pal.bg_bot, 0.5),
                    (pal.frosted_top_a + pal.frosted_bot_a) * 0.5,
                );
                let solid = lerp3(pal.solid_top, pal.solid_bot, 0.5);
                for (mode, p) in [("glass", glass), ("frosted", frosted), ("solid", solid)] {
                    // 1) 正文与强调色 token：底色 → 主题晕 → 正文。
                    let halo = over(p, pal.text_stroke, pal.text_stroke_a);
                    for (name, col) in [
                        ("text", pal.text),
                        ("text2", pal.text2),
                        ("text3", pal.text3),
                        ("accent_soft", pal.accent_soft),
                        ("danger", pal.danger),
                    ] {
                        let ratio = cr(col, halo);
                        assert!(
                            ratio >= 4.5,
                            "theme={theme:?} mode={mode} backdrop={bd:?} token={name} CR={ratio:.2} < 4.5"
                        );
                    }
                    // 2) hover / pressed 行底色上，正文 + 主题晕仍 ≥4.5。
                    for a in [pal.row_hover_a, (pal.row_hover_a * pal.row_press_scale).min(0.6)] {
                        let bg = over(p, pal.row_hover, a);
                        let bg_halo = over(bg, pal.text_stroke, pal.text_stroke_a);
                        let ratio = cr(pal.text, bg_halo);
                        assert!(
                            ratio >= 4.5,
                            "theme={theme:?} mode={mode} bd={bd:?} hover/press text CR={ratio:.2}"
                        );
                    }
                    // 3) 危险行 hover/press 共用 danger_bg 定稿 α；danger 字 + 主题晕 ≥4.5。
                    let danger_bg = over(p, pal.danger_bg, pal.danger_bg_a);
                    let danger_halo = over(danger_bg, pal.text_stroke, pal.text_stroke_a);
                    let ratio = cr(pal.danger, danger_halo);
                    assert!(
                        ratio >= 4.5,
                        "theme={theme:?} mode={mode} bd={bd:?} danger hover/press CR={ratio:.2}"
                    );
                    // 4) 焦点环：4px 内侧主题晕 → 2px 焦点环，相邻对比 ≥3.0。
                    let focus_ratio = cr(pal.focus, halo);
                    assert!(
                        focus_ratio >= 3.0,
                        "theme={theme:?} mode={mode} bd={bd:?} focus CR={focus_ratio:.2}"
                    );
                    // 5) 主按钮不透明蓝底、无晕，文字仍 ≥4.5。
                    let primary_ratio = cr(pal.primary_text, pal.primary_bot);
                    assert!(primary_ratio >= 4.5, "primary CR={primary_ratio:.2}");
                }
            }
        }

        // 浅色主题按用户要求取消白色文字描边（text_stroke_a=0）与顶部白色高光；
        // 不再对深色壁纸保证 4.5，只验证实色与浅/中灰背板上的主文字可读性。
        let light = palette(Theme::Light);
        assert_eq!(light.text_stroke_a, 0.0, "浅色主题不应再画白色文字描边");
        assert_eq!(light.highlight_a, 0.0, "浅色菜单不应再有白色内高光");
        for bd in [[128.0, 128.0, 128.0], [245.0, 248.0, 252.0], [255.0, 255.0, 255.0]] {
            let glass = over(
                bd,
                lerp3(light.bg_top, light.bg_bot, 0.5),
                (light.bg_top_a + light.bg_bot_a) * 0.5,
            );
            let frosted = over(
                bd,
                lerp3(light.bg_top, light.bg_bot, 0.5),
                (light.frosted_top_a + light.frosted_bot_a) * 0.5,
            );
            let solid = lerp3(light.solid_top, light.solid_bot, 0.5);
            for (mode, p) in [("glass", glass), ("frosted", frosted), ("solid", solid)] {
                let ratio = cr(light.text, p);
                assert!(
                    ratio >= 4.5,
                    "theme=Light mode={mode} backdrop={bd:?} text CR={ratio:.2} < 4.5"
                );
            }
        }
    }

    /// 遮罩覆盖率统计（墨迹像素数 / 灰阶中间值像素数），供 P2 灰阶与字重断言使用。
    fn ink_stats(m: &TextMask) -> (usize, usize, u32) {
        let mut solid = 0usize;
        let mut mid = 0usize;
        let mut total = 0u32;
        for &c in &m.cov {
            if c > 0 {
                total += u32::from(c);
            }
            if c > 8 {
                solid += 1;
            }
            if c > 8 && c < 247 {
                mid += 1;
            }
        }
        (solid, mid, total)
    }

    /// P2：cosmic-text + SwashCache 遮罩取代 GDI DrawTextW 后的质量契约。
    ///
    /// - 灰阶平滑：边缘存在大量中间 alpha（不是二值锯齿）；
    /// - 真实字重：同字号 600 的遮罩墨量 > 400；
    /// - 空串 / 纯空白不产出墨迹；
    /// - Time 等宽数字槽：不同秒数的数字串墨迹宽度稳定（逐位同宽）。
    #[test]
    fn p2_text_mask_is_grayscale_with_true_weights_and_tabular_time() {
        let title = build_text_mask("设置与诊断 Meowody 02:18", TextKind::Title, 1.0);
        assert!(title.ink.is_some(), "正常文本必须产出墨迹包围盒");
        let (solid, mid, _) = ink_stats(&title);
        assert!(solid > 100, "墨迹像素过少：{solid}");
        assert!(
            mid > solid / 4,
            "灰阶平滑度不足：中间 alpha 像素 {mid} / 墨迹 {solid}（疑似退化成二值/点阵）"
        );

        // 同字号 14.0 / 同文本：600（Semibold）墨量必须严格大于 400（Regular）。
        let regular = build_text_mask_with("设置 Meowody", 14.0, 400, false, 1.0);
        let semibold = build_text_mask_with("设置 Meowody", 14.0, 600, false, 1.0);
        let (_, _, ink_regular) = ink_stats(&regular);
        let (_, _, ink_semibold) = ink_stats(&semibold);
        assert!(
            ink_semibold > ink_regular,
            "600 遮罩墨量应大于 400：semibold={ink_semibold} regular={ink_regular}"
        );
        assert!(
            ink_semibold > ink_regular + ink_regular / 20,
            "字重差异应可感知（至少 5% 墨量差）：semibold={ink_semibold} regular={ink_regular}"
        );

        // 空串 / 纯空白：不产出墨迹，遮罩为空。
        let empty = build_text_mask("", TextKind::Row, 1.0);
        assert_eq!((empty.w, empty.h, empty.cov.len()), (0, 0, 0));
        assert!(empty.ink.is_none());
        let blank = build_text_mask("   ", TextKind::Row, 1.0);
        assert!(blank.ink.is_none(), "纯空白不得产出墨迹");

        // Time 等宽数字槽：每位数占同一槽宽（数字在槽内居中），整串布局宽度不随秒数跳动。
        // 墨迹包围盒取最左/最右字形的实际墨迹，因此对照字符串的两端也用同宽度的数字。
        let t1 = build_text_mask("02:18", TextKind::Time, 1.0);
        let t2 = build_text_mask("04:32", TextKind::Time, 1.0);
        let t3 = build_text_mask("06:47", TextKind::Time, 1.0);
        let w = |m: &TextMask| m.ink.map(|(x0, _, x1, _)| x1 - x0).unwrap_or(0);
        assert!(w(&t1) > 0, "时间遮罩必须有墨迹");
        for (label, other) in [("04:32", &t2), ("06:47", &t3)] {
            assert!(
                (w(&t1) - w(other)).abs() <= 1,
                "tabular 时间宽度应稳定：02:18={} vs {label}={}",
                w(&t1),
                w(other)
            );
        }
    }

    /// P2：遮罩缓存键含 `scale.to_bits()` —— DPI 变化必须重建出不同尺寸的遮罩而不是复用旧值。
    #[test]
    fn p2_text_cache_key_includes_scale_and_rebuilds_on_dpi_change() {
        let layout = Layout::compute(96);
        assert_eq!(layout.scale, 1.0, "前提：96 DPI = 1.0x");
        let mut cache = TextCache::new();
        let m100 = get_mask(&mut cache, TextKind::Title, "设置", 1.0);
        let h100 = (m100.w, m100.h, m100.ink);
        assert!(h100.2.is_some());
        assert_eq!(cache.len(), 1);
        let m150 = get_mask(&mut cache, TextKind::Title, "设置", 1.5);
        let h150 = (m150.w, m150.h, m150.ink);
        assert!(h150.2.is_some());
        assert_eq!(cache.len(), 2, "100% 与 150% 必须各占一条缓存（键含 scale）");
        assert!(
            h150.1 > h100.1 && h150.0 >= h100.0,
            "150% 遮罩应比 100% 更大：{h100:?} vs {h150:?}"
        );
        assert!(
            cache.contains_key(&(TextKind::Title.idx(), 1.0f32.to_bits(), "设置".to_string()))
                && cache.contains_key(&(TextKind::Title.idx(), 1.5f32.to_bits(), "设置".to_string())),
            "缓存键必须带 scale 位模式"
        );
        // 同一 scale 再取：命中旧条目（不新增条目，尺寸与 100% 一致）。
        let again = get_mask(&mut cache, TextKind::Title, "设置", 1.0);
        assert_eq!((again.w, again.h, again.ink), h100);
        assert_eq!(cache.len(), 2, "同 scale 必须命中缓存");

        // 125% DPI 的 Layout：draw_text 不会 panic 且在画布内留下墨迹。
        let layout_125 = Layout::compute(120);
        assert_eq!(layout_125.scale, 1.25);
        let mut px = vec![0u32; (layout_125.win_w * layout_125.win_h) as usize];
        let mut c125 = TextCache::new();
        draw_text(
            &mut px,
            &layout_125,
            &mut c125,
            TextKind::Title,
            "设置",
            [1.0, 1.0, 1.0],
            1.0,
            HAlign::Left(60.0),
            80.0,
        );
        assert!(px.iter().any(|&p| p != 0), "125% 下 draw_text 必须真的画出像素");
    }

    /// P2：空串 / 超长标题省略（`fit_text`）仍按实测墨迹宽度截断并加省略号。
    #[test]
    fn p2_fit_text_truncates_long_title_with_ellipsis_and_keeps_short_text() {
        let layout = Layout::compute(96);
        let mut cache = TextCache::new();
        let short = "夜航";
        assert_eq!(fit_text(&mut cache, &layout, TextKind::Title, short, 120.0), short);
        let long = "这是一首名字非常非常非常长的歌曲标题用来验证省略号截断逻辑是否符合预期";
        let fitted = fit_text(&mut cache, &layout, TextKind::Title, long, 120.0);
        assert!(fitted.ends_with('…'), "超长标题必须以省略号结尾：{fitted:?}");
        assert!(fitted.chars().count() < long.chars().count(), "必须真的截短");
        assert!(
            ink_width(&mut cache, &layout, TextKind::Title, &fitted) <= 120.0,
            "截断后的墨迹宽度不得超过 max_logical"
        );
        // 空串原样返回，不 panic、不查遮罩。
        assert_eq!(fit_text(&mut cache, &layout, TextKind::Title, "", 120.0), "");
        // 刚好放得下的文本不截断。
        let fits = "夜航";
        let w = ink_width(&mut cache, &layout, TextKind::Title, fits);
        assert_eq!(fit_text(&mut cache, &layout, TextKind::Title, fits, w + 0.5), fits);
    }

    /// P2：亚像素落位 —— 小数 y 的半像素位移会改变抗锯齿覆盖率（不是整像素跳变）。
    #[test]
    fn p2_draw_text_subpixel_placement_blends_edges_instead_of_rounding() {
        let layout = Layout::compute(96);
        let render = |center_y: f32| {
            let mut cache = TextCache::new();
            let mut px = vec![0u32; (layout.win_w * layout.win_h) as usize];
            draw_text(
                &mut px,
                &layout,
                &mut cache,
                TextKind::Title,
                "设置",
                [1.0, 1.0, 1.0],
                1.0,
                HAlign::Left(60.0),
                center_y,
            );
            px
        };
        // 0.25px、0.5px 的小数偏移不应等价于整像素取整后的结果。
        let a = render(80.0);
        let b = render(80.5);
        assert_ne!(a, b, "0.5px 小数落位必须产生不同的采样结果（旧实现会 round 成同一帧）");
        let c = render(81.0);
        // 整像素落位：80.0 与 81.0 是纯平移，墨迹总量应一致（近似）。
        let sum = |px: &[u32]| px.iter().map(|&p| u64::from(p >> 24)).sum::<u64>();
        let (sa, sb, sc_) = (sum(&a), sum(&b), sum(&c));
        assert!(sa > 0 && sb > 0 && sc_ > 0, "三帧都必须有墨迹");
        let (lo, hi) = (sa.min(sc_), sa.max(sc_));
        assert!(
            sb >= lo / 2 && sb <= hi * 2,
            "亚像素插值不应显著改变墨迹总能量：{sa} / {sb} / {sc_}"
        );
    }

    /// v2.1 §4.4：进度条不再画 8px 滑块圆点，只按真实比例画已播段。
    #[test]
    fn v21_progress_has_no_handle_and_uses_real_ratio() {
        assert_eq!(progress_fill_width(224.0, 0.0), 0.0);
        assert_eq!(progress_fill_width(224.0, 0.5), 112.0);
        assert_eq!(progress_fill_width(224.0, f32::NAN), 0.0);
        let layout = Layout::compute(96);
        let base = vec![0u32; (layout.win_w * layout.win_h) as usize];
        let mut px = base.clone();
        paint_progress(&mut px, &layout, 0.5, palette(Theme::Dark).accent);
        // 轨道上方/滑块位置（原白点 cy=100 ±4）不再有额外亮像素；填充只在 track 的 y 范围内。
        let at = |x: i32, y: i32| px[y as usize * layout.win_w as usize + x as usize];
        let cx = ((layout.track.x + layout.track.w * 0.5 + OFF_X) * layout.scale).round() as i32;
        let cy = ((layout.track.y + 4.0 + OFF_Y) * layout.scale).round() as i32;
        assert_eq!(at(cx, cy), 0, "滑块圆点已删除，轨道上方不得出现亮像素");
        let fx = ((layout.track.x + 10.0 + OFF_X) * layout.scale).round() as i32;
        let fy = ((layout.track.y + layout.track.h * 0.5 + OFF_Y) * layout.scale).round() as i32;
        assert_ne!(at(fx, fy), 0, "已播段仍按真实比例填充");
    }

    #[test]
    fn v22_progress_uses_solid_accent_fill() {
        let dark = palette(Theme::Dark);
        let light = palette(Theme::Light);
        assert_eq!(dark.accent, rgb(10, 132, 255));
        assert_eq!(light.accent, rgb(0, 122, 255));
        assert_eq!(dark.accent, dark.primary_top, "已播段与主按钮同属 accent 色族");

        let layout = Layout::compute(96);
        let mut px = vec![0u32; (layout.win_w * layout.win_h) as usize];
        paint_progress(&mut px, &layout, 1.0, dark.accent);
        let fx = ((layout.track.x + 10.0 + OFF_X) * layout.scale).round() as i32;
        let fy = ((layout.track.y + layout.track.h * 0.5 + OFF_Y) * layout.scale).round() as i32;
        let actual = px[fy as usize * layout.win_w as usize + fx as usize];
        assert_eq!(
            actual,
            over_u32(0, dark.accent, 1.0),
            "整段进度应使用单一 accent，而不是旧的青紫渐变"
        );
    }

    /// v2.1 §4.4：封面静态细描边环不再画 186° 假进度彩色弧。
    #[test]
    fn v21_cover_ring_is_static_neutral_without_fake_arc() {
        let layout = Layout::compute(96);
        let base = build_base(&layout, Theme::Dark, Effect::Solid);
        let cx = layout.cover.x + layout.cover.w * 0.5;
        let cy = layout.cover.y + layout.cover.h * 0.5;
        let r_mid = layout.cover.w * 0.5 - layout.ring_thickness * 0.5;
        let mut rgb_samples = Vec::new();
        for deg in [210.0f32, 260.0, 310.0, 360.0, 50.0] {
            let a = deg.to_radians();
            let lx = cx + r_mid * a.cos();
            let ly = cy + r_mid * a.sin();
            let x = ((lx + OFF_X) * layout.scale).round() as i32;
            let y = ((ly + OFF_Y) * layout.scale).round() as i32;
            let p = base[y as usize * layout.win_w as usize + x as usize];
            rgb_samples.push([(p >> 16) & 0xff, (p >> 8) & 0xff, p & 0xff]);
        }
        // 全部环采样应共享同一中性蓝灰底+柔光色相（b−r 基本一致），不再有青/蓝/紫彩色弧。
        let chroma: Vec<i32> = rgb_samples.iter().map(|c| c[2] as i32 - c[0] as i32).collect();
        let spread = chroma.iter().max().unwrap() - chroma.iter().min().unwrap();
        assert!(
            spread <= 10,
            "封面环应为静态中性描边（色相一致），采样={rgb_samples:?} chroma={chroma:?}"
        );
        // 彩色假弧的核心特征：某些角度 r/g/b 会出现强青/紫偏离（如旧 109,233,220）。
        for c in rgb_samples {
            assert!(!(c[1] > c[0] + 60), "不应出现高饱和青色弧像素: {c:?}");
            assert!(!(c[2] > c[1] + 60), "不应出现高饱和蓝紫弧像素: {c:?}");
        }
    }

    fn region_checksum(px: &[u32], layout: &Layout, r: FRect) -> u64 {
        let s = layout.scale;
        let x0 = ((r.x + OFF_X) * s).floor() as i32;
        let y0 = ((r.y + OFF_Y) * s).floor() as i32;
        let x1 = ((r.x + r.w + OFF_X) * s).ceil() as i32;
        let y1 = ((r.y + r.h + OFF_Y) * s).ceil() as i32;
        let mut sum = 0u64;
        for y in y0.max(0)..y1.min(layout.win_h) {
            for x in x0.max(0)..x1.min(layout.win_w) {
                sum = sum
                    .wrapping_mul(131)
                    .wrapping_add((px[y as usize * layout.win_w as usize + x as usize] & 0x00ff_ffff) as u64);
            }
        }
        sum
    }

    fn changed_item_regions(px: &[u32], base_px: &[u32], layout: &Layout, rects: &[FRect]) -> Vec<usize> {
        let mut out = Vec::new();
        for (i, r) in rects.iter().enumerate() {
            if region_checksum(px, layout, *r) != region_checksum(base_px, layout, *r) {
                out.push(i);
            }
        }
        out
    }

    /// v2.1 §4.6：即使 hover 与 focus 指向不同项，画面也只高亮 `last_input` 对应的唯一一行。
    #[test]
    fn v21_render_highlights_at_most_one_row_for_glass_and_tray() {
        use crate::glass_menu::{ActiveInput, MenuSession};
        let layout = Layout::compute(96);
        let base = build_base(&layout, Theme::Dark, Effect::Solid);
        let rects: Vec<FRect> = (0..crate::glass_menu::ACTIONS.len())
            .map(|i| item_rect(&layout, i))
            .collect();
        let render = |hover, focus, last_input| {
            let model = crate::glass_menu::MenuModel {
                can_previous: true,
                can_toggle: true,
                can_next: true,
                ..Default::default()
            };
            let mut ui = MenuSession {
                layout,
                theme: Theme::Dark,
                base: base.clone(),
                model,
                text_cache: TextCache::new(),
                hover,
                pressed: None,
                focus,
                focus_visible: true,
                last_input,
            };
            render_frame(&mut ui)
        };
        let baseline = render(None, None, ActiveInput::Mouse);
        let mouse_state = render(Some(1), Some(4), ActiveInput::Mouse);
        let changed = changed_item_regions(&mouse_state, &baseline, &layout, &rects);
        assert_eq!(changed, vec![1], "鼠标活跃时仅 hover 项高亮，focus 项不得同时亮");
        let kbd_state = render(Some(1), Some(4), ActiveInput::Keyboard);
        let changed = changed_item_regions(&kbd_state, &baseline, &layout, &rects);
        assert_eq!(changed, vec![4], "键盘活跃时仅 focus 项高亮，hover 项不得同时亮");

        // 末两条操作行也有独立高亮区域（悬停/按下底色循环覆盖全部 6 项）。
        for idx in [4usize, 5] {
            let state = render(Some(idx), None, ActiveInput::Mouse);
            let changed = changed_item_regions(&state, &baseline, &layout, &rects);
            assert_eq!(changed, vec![idx], "操作项 {idx} 悬停未能独立高亮");
        }

        // 托盘菜单同样只允许一个 active 行。
        let tlayout = Layout::compute_tray(96);
        let tbase = build_tray_base(&tlayout, Theme::Dark, Effect::Solid);
        let trects: Vec<FRect> = tlayout.tray_rows.to_vec();
        let tmodel = crate::tray_menu::TrayMenuModel {
            visible: true,
            ..Default::default()
        };
        let trender = |hover, focus, last_input| {
            let mut ui = TrayPaintState {
                layout: tlayout,
                theme: Theme::Dark,
                base: tbase.clone(),
                model: tmodel.clone(),
                text_cache: TextCache::new(),
                hover,
                pressed: None,
                focus,
                focus_visible: true,
                last_input,
            };
            render_tray_frame(&mut ui)
        };
        let tbaseline = trender(None, None, ActiveInput::Mouse);
        let tm = trender(Some(0), Some(4), ActiveInput::Mouse);
        assert_eq!(changed_item_regions(&tm, &tbaseline, &tlayout, &trects), vec![0]);
        let tk = trender(Some(0), Some(4), ActiveInput::Keyboard);
        assert_eq!(changed_item_regions(&tk, &tbaseline, &tlayout, &trects), vec![4]);
    }

    /// 托盘 6 行与 `TRAY_ACTIONS` 一一对应，第 0 行不能再被额外标签挤偏一位。
    #[test]
    fn v22_tray_row_labels_match_actions_in_order() {
        let labels: Vec<&str> = (0..6).map(tray_row_label).collect();
        assert_eq!(
            labels,
            vec!["显示媒体条", "设置…", "关于…", "诊断信息…", "打开日志文件夹", "退出"]
        );
    }

    /// P1-20 高危回归：6 个动作的热区/绘制矩形必须全部非零、与命中热区一致且两两不相交。
    #[test]
    fn item_rect_covers_all_actions_with_nonzero_disjoint_regions() {
        let layout = Layout::compute(96);
        let n = crate::glass_menu::ACTIONS.len();
        assert_eq!(n, 6);
        assert_eq!(layout.rows.len(), n - BUTTON_COUNT);
        assert_eq!(layout.hits.len(), n);
        let rects: Vec<FRect> = (0..n).map(|i| item_rect(&layout, i)).collect();
        for (i, r) in rects.iter().enumerate() {
            assert!(r.w > 0.0 && r.h > 0.0, "动作 {i} 的绘制矩形为零: {r:?}");
            assert_eq!(*r, layout.hits[i], "动作 {i} 的绘制矩形必须与命中热区一致");
        }
        for i in 0..n {
            for j in (i + 1)..n {
                let (a, b) = (rects[i], rects[j]);
                let overlap = a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
                assert!(!overlap, "动作 {i} 与 {j} 的矩形相交: {a:?} / {b:?}");
            }
        }
    }

    fn glass_ui_for_render(
        layout: Layout,
        base: &[u32],
        model: crate::glass_menu::MenuModel,
        hover: Option<usize>,
        focus: Option<usize>,
        last_input: crate::glass_menu::ActiveInput,
    ) -> crate::glass_menu::MenuSession {
        crate::glass_menu::MenuSession {
            layout,
            theme: Theme::Dark,
            base: base.to_vec(),
            model,
            text_cache: TextCache::new(),
            hover,
            pressed: None,
            focus,
            focus_visible: true,
            last_input,
        }
    }

    fn danger_tint_pixels(px: &[u32], layout: &Layout, r: FRect) -> usize {
        let s = layout.scale;
        let x0 = ((r.x + OFF_X) * s).floor() as i32;
        let y0 = ((r.y + OFF_Y) * s).floor() as i32;
        let x1 = ((r.x + r.w + OFF_X) * s).ceil() as i32;
        let y1 = ((r.y + r.h + OFF_Y) * s).ceil() as i32;
        let mut n = 0;
        for y in y0.max(0)..y1.min(layout.win_h) {
            for x in x0.max(0)..x1.min(layout.win_w) {
                let p = px[y as usize * layout.win_w as usize + x as usize];
                let red = (p >> 16) & 0xff;
                let blue = p & 0xff;
                if red as i32 > blue as i32 + 40 {
                    n += 1;
                }
            }
        }
        n
    }

    /// 高危回归：真正渲染 6 项（含 3 个操作行）的标签/图标/危险色/提示/焦点环。
    #[test]
    fn render_frame_draws_all_actions_with_danger_hint_and_focus_aligned() {
        use crate::glass_menu::{ActiveInput, MenuModel};
        let layout = Layout::compute(96);
        let base = build_base(&layout, Theme::Dark, Effect::Solid);
        let model = MenuModel {
            can_previous: true,
            can_toggle: true,
            can_next: true,
            hotkeys_enabled: true,
            ..Default::default()
        };
        let mut ui = glass_ui_for_render(layout, &base, model.clone(), None, None, ActiveInput::Mouse);
        let px = render_frame(&mut ui);
        let quit_idx = crate::glass_menu::ACTIONS.len() - 1;
        let hide_idx = action_index(crate::glass_menu::GlassMenuAction::HideMediaBar);
        let settings_idx = action_index(crate::glass_menu::GlassMenuAction::OpenSettings);

        // 每个动作的标签都实际光栅化进了文本缓存，并且对应像素区域相对底图有变化。
        for i in 0..crate::glass_menu::ACTIONS.len() {
            let label = model.label(i);
            let kind = match i {
                0 | 2 => TextKind::Button,
                1 => TextKind::Primary,
                _ => TextKind::Row,
            };
            assert!(
                ui.text_cache
                    .contains_key(&(kind.idx(), layout.scale.to_bits(), label.clone())),
                "动作 {i} 的标签 {label:?} 未被实际绘制"
            );
            let rect = item_rect(&layout, i);
            assert_ne!(
                region_checksum(&px, &layout, rect),
                region_checksum(&base, &layout, rect),
                "动作 {i} 的绘制区域与静态底图完全相同（内容不可见）"
            );
        }
        assert_eq!(model.label(3), "设置…");
        assert_eq!(model.label(4), "隐藏媒体条");
        assert_eq!(model.label(5), "退出 Meowody");
        assert!(
            ui.text_cache
                .contains_key(&(TextKind::Hint.idx(), layout.scale.to_bits(), "Ctrl+Alt+H".into()))
        );

        // 危险色只落在「退出 Meowody」行，不再贴到「设置…」。
        let quit_rect = item_rect(&layout, quit_idx);
        let settings_rect = item_rect(&layout, settings_idx);
        assert!(danger_tint_pixels(&px, &layout, quit_rect) > 20, "退出行未使用危险色");
        assert_eq!(
            danger_tint_pixels(&px, &layout, settings_rect),
            0,
            "设置行不得使用危险色"
        );

        // Ctrl+Alt+H 提示文字落在「隐藏媒体条」行右侧。
        let hide_row = layout.rows[hide_idx - BUTTON_COUNT];
        let hint_rect = FRect {
            x: 218.0,
            y: hide_row.y,
            w: 68.0,
            h: hide_row.h,
        };
        assert_ne!(
            region_checksum(&px, &layout, hint_rect),
            region_checksum(&base, &layout, hint_rect),
            "快捷键提示未画在隐藏媒体条行"
        );

        // 新加的两行同样有可见焦点环与危险/普通悬停底色。
        for f in [hide_idx, quit_idx] {
            let mut focused = glass_ui_for_render(layout, &base, model.clone(), None, Some(f), ActiveInput::Keyboard);
            let fpx = render_frame(&mut focused);
            let rect = item_rect(&layout, f);
            assert_ne!(
                region_checksum(&fpx, &layout, rect),
                region_checksum(&px, &layout, rect),
                "焦点 {f} 缺少可见焦点环"
            );
            let mut hovered = glass_ui_for_render(layout, &base, model.clone(), Some(f), None, ActiveInput::Mouse);
            let hpx = render_frame(&mut hovered);
            assert_ne!(
                region_checksum(&hpx, &layout, rect),
                region_checksum(&px, &layout, rect),
                "悬停 {f} 缺少底色反馈"
            );
        }
        let mut hover_quit = glass_ui_for_render(layout, &base, model, Some(quit_idx), None, ActiveInput::Mouse);
        let hq = render_frame(&mut hover_quit);
        assert!(
            danger_tint_pixels(&hq, &layout, quit_rect) > danger_tint_pixels(&px, &layout, quit_rect),
            "退出行悬停应叠加危险底色"
        );
    }

    /// v2.4：菜单底图只有薄染色层（不再烘焙抓屏底图）；三档互相可区分，实底完全不透明，
    /// 面板内最小 alpha 即染色强度，投影只留在面板外。
    #[test]
    fn v24_menu_base_tints_are_thin_and_distinct_with_shadow_outside_panel() {
        let layout = Layout::compute(144);
        let w = layout.win_w as usize;
        let s = layout.scale;
        let inside = |x: f32, y: f32| {
            let px = ((OFF_X + x) * s) as usize;
            let py = ((OFF_Y + y) * s) as usize;
            py * w + px
        };
        // 面板内缩 10 逻辑 px 的区域里取最小 alpha：所有内容（边框 / 分隔线 / 文字底色）
        // 只会叠加 alpha，最小值就是染色层的上下限。
        let min_alpha = |base: &[u32]| -> u32 {
            let mut min = 255u32;
            for ly in (10..(MENU_H as i32 - 10)).step_by(2) {
                for lx in (10..(MENU_W as i32 - 10)).step_by(2) {
                    min = min.min((base[inside(lx as f32, ly as f32)] >> 24) & 0xff);
                }
            }
            min
        };
        let glass = build_base(&layout, Theme::Dark, Effect::Glass);
        let frosted = build_base(&layout, Theme::Dark, Effect::Frosted);
        let solid = build_base(&layout, Theme::Dark, Effect::Solid);
        let a_glass = min_alpha(&glass);
        let a_frosted = min_alpha(&frosted);
        let a_solid = min_alpha(&solid);
        assert!(
            (62..=74).contains(&a_glass),
            "玻璃染色最小 alpha={a_glass} 应在 24–30% 量级"
        );
        assert!(
            (72..=86).contains(&a_frosted),
            "磨砂染色最小 alpha={a_frosted} 应在 28–34% 量级"
        );
        assert_eq!(a_solid, 255, "不透明档实底应全覆盖");
        assert!(a_frosted > a_glass + 5, "磨砂染色应略厚于玻璃");
        // 面板外的投影区仍有柔和阴影（面板左侧 10 逻辑 px 的留白处）。
        let sx = ((OFF_X - 10.0) * s) as usize;
        let sy = ((OFF_Y + 129.0) * s) as usize;
        let shadow_px = glass[sy * w + sx];
        assert!(((shadow_px >> 24) & 0xff) > 0, "面板外投影丢失");
        // 合成后的逐像素 RGB 也不能退化成实色：玻璃/磨砂底图半透明，不透明档全不透明。
        let semi = glass.iter().filter(|p| ((*p >> 24) & 0xff) < 128).count();
        assert!(semi > (w * layout.win_h as usize) / 2, "玻璃档过半像素应为半透明");
    }

    /// v2.4：文字遮罩必须带外扩描边覆盖率（深色主题黑晕 / 浅色主题白晕），且描边比正文大一圈。
    #[test]
    fn v24_text_masks_carry_stroke_halo() {
        let m = build_text_mask("设置与诊断 Meowody", TextKind::Title, 1.0);
        assert!(!m.stroke_cov.is_empty(), "描边覆盖率缺失");
        assert!(m.stroke_w > m.w && m.stroke_h > m.h, "描边遮罩应比正文遮罩大一圈");
        assert!(m.stroke_cov.iter().any(|&c| c > 32), "描边覆盖率应有有效墨迹");
        assert_eq!(m.stroke_r, 2);
    }
}
