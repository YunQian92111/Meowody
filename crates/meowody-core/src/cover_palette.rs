// SPDX-License-Identifier: GPL-3.0-only
//! 批次 5：封面柔光的取色（`MEDIA_BAR_SPEC` §3.1、§4.3）。
//!
//! 纯函数层：输入当前封面图（与 `cover_texture` 同一张 RGBA），输出一对
//! **低饱和归一**后的颜色：
//!
//! - `main`：饱和度最高、面积最大的色相簇（示例封面 → 青瓷 `≈#58DED4`）；
//! - `accent`：与主色相相差 ≥ 60° 的次强簇（示例封面 → 暖杏 `≈#F6C596`）。
//!
//! 约束（§3.1）：
//! - 两色都做低饱和归一：`S ∈ [0.52, 0.86]`、`L ∈ [0.56, 0.74]`；
//! - 暗色封面不过曝：主色 `L ≤ 0.70`；近黑封面（原 `L < 0.18`）把主色 `L` 提到
//!   `0.58`（保持色相）；
//! - 浅色封面不发灰：`S` 下界 `0.52`；若原色 `S < 0.18`（灰/米白）→ 整个调色板
//!   回落到静水兜底（青瓷 + 暖杏），而不是硬凑一个灰雾。
//!
//! 另外由调色板派生**封面柔光**的三色渐变（§4.3 方案 A）：
//! - 深色：`#68E4D7 → #8AC0FF 50% → #FFD3A2`（兜底青瓷/暖杏时的设计稿值）；
//! - 浅色：`#12A8A0 → #3D8BE8 50% → #DB9B60`；
//!
//! 中点不是简单的主辅混色，而是向天蓝偏移的「水光蓝」；端点由主/辅色按色相保持
//! 的方式向亮（深）或向暗（浅）归一，因此换歌后渐变随封面走。封面柔光通过
//! [`CoverPalette::wave_stops`] 取用这一组三色渐变。

/// 静水兜底主色（青瓷）。
pub const FALLBACK_MAIN: [u8; 3] = [0x5C, 0xE0, 0xD4];
/// 静水兜底辅色（暖杏）。
pub const FALLBACK_ACCENT: [u8; 3] = [0xF6, 0xC4, 0x96];
/// 饱和度归一区间下界（§3.1「浅色封面不发灰」）。
pub const PALETTE_S_MIN: f32 = 0.52;
/// 饱和度归一区间上界。
pub const PALETTE_S_MAX: f32 = 0.86;
/// 明度归一区间下界。
pub const PALETTE_L_MIN: f32 = 0.56;
/// 明度归一下界（主色：暗色封面不过曝 → L ≤ 0.70）。
pub const PALETTE_L_MAX_MAIN: f32 = 0.70;
/// 明度归一上界（辅色可用到 0.74）。
pub const PALETTE_L_MAX_ACCENT: f32 = 0.74;
/// 近黑封面的主色明度下限：L < 0.18 的封面把主色提到 0.58（保持色相）。
pub const NEAR_BLACK_LIFT_L: f32 = 0.58;
/// 近黑封面的判定阈值（原始主色 L < 0.18）。
pub const NEAR_BLACK_L: f32 = 0.18;
/// 灰/米白封面判定：原始主色 S < 0.18 → 回落场景兜底色。
pub const GRAY_COVER_S: f32 = 0.18;
/// 辅色与主色相的最小夹角（度）。
pub const ACCENT_MIN_HUE_GAP: f32 = 60.0;

/// 一段由封面派生的渐变色（0..255 sRGB）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoverPalette {
    /// 归一化后的主色。
    pub main: [u8; 3],
    /// 归一化后的辅色。
    pub accent: [u8; 3],
    /// 是否真的来自封面（`false` = 兜底静水主题色）。
    pub from_cover: bool,
}

impl CoverPalette {
    /// 静水兜底：青瓷 + 暖杏（无封面 / 无曲目 / 封面过灰时使用）。
    pub const fn fallback() -> Self {
        Self {
            main: FALLBACK_MAIN,
            accent: FALLBACK_ACCENT,
            from_cover: false,
        }
    }

    /// 在两套调色板之间线性插值（切歌 160ms 交叉换色用）。
    pub fn lerp(a: &Self, b: &Self, t: f32) -> Self {
        let t = if t.is_finite() { t.clamp(0.0, 1.0) } else { 0.0 };
        let m = mix_rgb(a.main, b.main, t);
        let c = mix_rgb(a.accent, b.accent, t);
        // 任何一端来自封面，就认为结果仍属封面派生（只影响调试/测试展示）。
        Self {
            main: m,
            accent: c,
            from_cover: if t < 0.5 { a.from_cover } else { b.from_cover },
        }
    }

    /// v2.1 B4 实验 E2（U9）：仅用于 160ms 换色中间帧的 OKLab 插值（默认关，由 app 层 env 开关选择）。
    ///
    /// 依据 OKLab 公开数学标准（Björn Ottosson, 2020）手写实现，不照搬任何前端库代码：
    /// - 端点精确直通：`t <= 0` 或非有限 → `a`，`t >= 1` → `b`；
    /// - 中间帧在 OKLab 感知均匀空间线性插值，避免 sRGB 插值在互补色中点发灰。
    pub fn lerp_oklab(a: &Self, b: &Self, t: f32) -> Self {
        if !t.is_finite() || t <= 0.0 {
            return *a;
        }
        if t >= 1.0 {
            return *b;
        }
        let m = oklab_mix(a.main, b.main, t);
        let c = oklab_mix(a.accent, b.accent, t);
        Self {
            main: m,
            accent: c,
            from_cover: if t < 0.5 { a.from_cover } else { b.from_cover },
        }
    }

    /// 封面柔光的三色渐变（深 / 浅各一套；`main` / `accent` 派生的三个色标）。
    ///
    /// `dark=true` 给深色任务栏（略提亮、偏水光）；`dark=false` 给浅色任务栏
    /// （略压暗，保证在浅底上的对比度）。兜底调色板下近似设计稿的
    /// `#68E4D7 → #8AC0FF → #FFD3A2` / `#12A8A0 → #3D8BE8 → #DB9B60`。
    pub fn wave_stops(&self, dark: bool) -> [[u8; 3]; 3] {
        let (mh, ms, ml) = rgb_to_hsl_pub(self.main);
        let (ah, as_, al) = rgb_to_hsl_pub(self.accent);
        let (st0, st2) = if dark {
            let m = hsl_to_rgb(mh, ms.clamp(0.60, 0.86), (ml + 0.03).clamp(0.62, 0.74));
            let a = hsl_to_rgb(ah, as_.clamp(0.62, 0.82), (al + 0.02).clamp(0.74, 0.82));
            (m, a)
        } else {
            let m = hsl_to_rgb(mh, ms.clamp(0.62, 0.78), 0.39);
            let a = hsl_to_rgb(ah, as_.clamp(0.58, 0.70), 0.62);
            (m, a)
        };
        let mid_base = mix_rgb(st0, st2, 0.5);
        let blue = if dark { [0x82, 0xBE, 0xFF] } else { [0x3D, 0x8B, 0xE8] };
        let mid = mix_rgb(mid_base, blue, 0.90);
        [st0, mid, st2]
    }
}

/// 默认调色板：青瓷 + 暖杏、`from_cover=false`。无封面 / 无曲目时用。
pub const fn fallback_palette() -> CoverPalette {
    CoverPalette::fallback()
}

/// 无封面 / 无效输入时的兜底：直接返回 [`CoverPalette::fallback`]。
pub fn cover_palette(rgba: Option<(&[u8], u32, u32)>) -> CoverPalette {
    match rgba {
        Some((pixels, w, h)) => cover_palette_from_rgba(pixels, w, h),
        None => CoverPalette::fallback(),
    }
}

/// 从封面 RGBA 取色；灰/无效/空 → 兜底静水主题色（`from_cover=false`）。
pub fn cover_palette_from_rgba(rgba: &[u8], width: u32, height: u32) -> CoverPalette {
    match extract_cover_palette(rgba, width, height) {
        Some((main, accent)) => CoverPalette {
            main,
            accent,
            from_cover: true,
        },
        None => CoverPalette::fallback(),
    }
}

/// 纯取色：返回归一化后的 `(main, accent)`；灰/无效/空返回 `None`。
///
/// 算法（自写，不走 `meowody-media` 的 `extract_accent`，因为那边只要一个强调色）：
/// 1. 最多 24×24 均匀采样；跳过透明像素；
/// 2. 转 HSL：`S < 0.18`（灰/米白）不参与投票；几乎纯黑（`L < 0.04`）不参与；
/// 3. 按色相 30° 一档（12 桶）投票：票权 = 饱和度 × 面积 × 明度居中权重；
/// 4. 主色 = 票数最高的桶的加权平均色；辅色 = 与主色相（圆周距离）≥ 60° 的
///    票数最高桶；找不到合格辅色 → 用兜底暖杏；
/// 5. 归一化 S/L 并处理近黑提亮（见模块文档）。
pub fn extract_cover_palette(rgba: &[u8], width: u32, height: u32) -> Option<([u8; 3], [u8; 3])> {
    const BUCKETS: usize = 12;
    if width == 0 || height == 0 || rgba.len() < 4 {
        return None;
    }
    let w = width as usize;
    let h = height as usize;
    if rgba.len() < w.saturating_mul(h).saturating_mul(4) {
        return None;
    }
    let mut votes = [0f64; BUCKETS];
    let mut sums = [[0f64; 3]; BUCKETS];

    // 最多 24×24 个采样点：小封面逐像素，大封面均匀抽样。
    let step = (w.max(h) / 24).max(1);
    let mut sampled = 0usize;
    let mut gray_or_empty = true;
    for y in (0..h).step_by(step) {
        for x in (0..w).step_by(step) {
            let at = (y * w + x) * 4;
            if rgba[at + 3] < 128 {
                continue; // 透明像素不参与
            }
            sampled += 1;
            let r = rgba[at] as f32 / 255.0;
            let g = rgba[at + 1] as f32 / 255.0;
            let b = rgba[at + 2] as f32 / 255.0;
            let (hue, sat, light) = rgb_to_hsl(r, g, b);
            if sat < GRAY_COVER_S || light < 0.04 {
                continue;
            }
            gray_or_empty = false;
            // 明度居中权重：0.5 附近权重最高；暗部保留 0.3 底权，让近黑但有色的封面
            // 仍能投出主色（随后由 L 提亮到 0.58）。
            let mid_weight = (1.0 - (light - 0.5).abs() * 2.0).max(0.0);
            let weight = (sat as f64) * (0.30 + 0.70 * mid_weight as f64);
            let bucket = ((hue / 30.0).floor() as usize).min(BUCKETS - 1);
            votes[bucket] += weight;
            sums[bucket][0] += r as f64 * weight;
            sums[bucket][1] += g as f64 * weight;
            sums[bucket][2] += b as f64 * weight;
        }
    }
    if sampled == 0 || gray_or_empty {
        return None; // 全透明 / 全灰 → 兜底
    }
    let (main_bucket, main_votes) = votes
        .iter()
        .enumerate()
        .fold((0usize, 0f64), |acc, (i, v)| if *v > acc.1 { (i, *v) } else { acc });
    if main_votes <= 0.0 {
        return None;
    }
    let main_mean = mean_color(&sums[main_bucket], main_votes);
    let (main_h, main_s, main_l) = rgb_to_hsl(main_mean[0], main_mean[1], main_mean[2]);

    // 辅色：色相与主色（用主色平均色相）圆周距离 ≥ 60° 的最高票桶。
    let (acc_bucket, acc_votes) = votes
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != main_bucket)
        .filter(|(i, _)| hue_distance_deg(bucket_center_hue(*i), main_h) >= ACCENT_MIN_HUE_GAP)
        .fold((None, 0f64), |acc, (i, v)| match acc {
            (None, w) if *v > 0.0 && *v > w => (Some(i), *v),
            (Some(_), w) if *v > w => (Some(i), *v),
            other => other,
        });
    let accent_norm = match acc_bucket {
        Some(b) if acc_votes > 0.0 => {
            let mean = mean_color(&sums[b], acc_votes);
            normalize_accent(mean)
        }
        _ => FALLBACK_ACCENT,
    };

    // 主色：过灰（S<0.18）已被投票跳过；剩下按归一并处理近黑提亮。
    let main_norm = normalize_main(main_s, main_l, main_h);
    Some((main_norm, accent_norm))
}

fn mean_color(sum: &[f64; 3], w: f64) -> [f32; 3] {
    let c = |x: f64| (x / w).clamp(0.0, 1.0) as f32;
    [c(sum[0]), c(sum[1]), c(sum[2])]
}

fn bucket_center_hue(i: usize) -> f32 {
    (i as f32) * 30.0 + 15.0
}

/// 两个色相在圆周上的最小夹角（度，0..180）。
fn hue_distance_deg(a: f32, b: f32) -> f32 {
    let d = (a - b).rem_euclid(360.0);
    if d > 180.0 { 360.0 - d } else { d }
}

fn normalize_main(s: f32, l: f32, hue: f32) -> [u8; 3] {
    // 近黑封面：保持色相、把 L 提到 0.58 再上色（否则柔光会吸成一块脏斑）。
    let l_out = if l < NEAR_BLACK_L {
        NEAR_BLACK_LIFT_L
    } else {
        // 暗色封面不过曝：主色 L 压到 ≤ 0.70。
        l.clamp(PALETTE_L_MIN, PALETTE_L_MAX_MAIN)
    };
    let s_out = s.clamp(PALETTE_S_MIN, PALETTE_S_MAX);
    hsl_to_rgb(hue, s_out, l_out)
}

fn normalize_accent(mean: [f32; 3]) -> [u8; 3] {
    let (h, s, l) = rgb_to_hsl(mean[0], mean[1], mean[2]);
    let l_out = if l < NEAR_BLACK_L {
        NEAR_BLACK_LIFT_L
    } else {
        l.clamp(PALETTE_L_MIN, PALETTE_L_MAX_ACCENT)
    };
    let s_out = s.clamp(PALETTE_S_MIN, PALETTE_S_MAX);
    hsl_to_rgb(h, s_out, l_out)
}

/// sRGB 两色线性混合（`t=0` → a，`t=1` → b）。
pub fn mix_rgb(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    let t = if t.is_finite() { t.clamp(0.0, 1.0) } else { 0.0 };
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round().clamp(0.0, 255.0) as u8;
    [m(a[0], b[0]), m(a[1], b[1]), m(a[2], b[2])]
}

/// v2.1 B4 E2：OKLab 空间两色混合（端点由调用方直通；中间 `t` 夹到 `(0,1)`）。
pub fn oklab_mix(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    let t = if t.is_finite() { t.clamp(0.0, 1.0) } else { 0.0 };
    if t <= 0.0 {
        return a;
    }
    if t >= 1.0 {
        return b;
    }
    let la = srgb_to_oklab(a);
    let lb = srgb_to_oklab(b);
    let l = la[0] + (lb[0] - la[0]) * t;
    let m = la[1] + (lb[1] - la[1]) * t;
    let s = la[2] + (lb[2] - la[2]) * t;
    oklab_to_srgb([l, m, s])
}

fn srgb_channel_to_linear(c: u8) -> f32 {
    let v = c as f32 / 255.0;
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_channel_to_srgb(v: f32) -> u8 {
    let v = v.clamp(0.0, 1.0);
    let s = if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0).round().clamp(0.0, 255.0) as u8
}

/// sRGB (0..255) → OKLab `(L, a, b)`（Ottosson 2020 公开转换）。
fn srgb_to_oklab(rgb: [u8; 3]) -> [f32; 3] {
    let r = srgb_channel_to_linear(rgb[0]);
    let g = srgb_channel_to_linear(rgb[1]);
    let b = srgb_channel_to_linear(rgb[2]);
    let l = 0.412_221_5 * r + 0.536_332_5 * g + 0.051_446 * b;
    let m = 0.211_903_5 * r + 0.680_699_5 * g + 0.107_397 * b;
    let s = 0.088_302_5 * r + 0.281_718_8 * g + 0.629_978_7 * b;
    let l_ = l.cbrt();
    let m_ = m.cbrt();
    let s_ = s.cbrt();
    [
        0.210_454_3 * l_ + 0.793_617_8 * m_ - 0.004_072 * s_,
        1.977_998_5 * l_ - 2.428_592_2 * m_ + 0.450_593_7 * s_,
        0.025_904 * l_ + 0.782_771_8 * m_ - 0.808_675_8 * s_,
    ]
}

/// OKLab → sRGB (0..255)，越界时夹到 0..255。
fn oklab_to_srgb(lab: [f32; 3]) -> [u8; 3] {
    let l_ = lab[0] + 0.396_337_8 * lab[1] + 0.215_803_8 * lab[2];
    let m_ = lab[0] - 0.105_561_3 * lab[1] - 0.063_854_2 * lab[2];
    let s_ = lab[0] - 0.089_484_2 * lab[1] - 1.291_485_5 * lab[2];
    let l = l_ * l_ * l_;
    let m = m_ * m_ * m_;
    let s = s_ * s_ * s_;
    let r = 4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_9 * s;
    let g = -1.268_438 * l + 2.609_757_4 * m - 0.341_319_4 * s;
    let b = -0.004_196_1 * l - 0.703_418_6 * m + 1.707_614_7 * s;
    [
        linear_channel_to_srgb(r),
        linear_channel_to_srgb(g),
        linear_channel_to_srgb(b),
    ]
}

/// RGB(0..1) → HSL（H 0..360，S/L 0..1）。
fn rgb_to_hsl(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let light = (max + min) / 2.0;
    let delta = max - min;
    if delta <= 1e-6 {
        return (0.0, 0.0, light);
    }
    let sat = if light > 0.5 {
        delta / (2.0 - max - min)
    } else {
        delta / (max + min)
    };
    let hue = if (max - r).abs() < 1e-6 {
        60.0 * (((g - b) / delta) % 6.0)
    } else if (max - g).abs() < 1e-6 {
        60.0 * ((b - r) / delta + 2.0)
    } else {
        60.0 * ((r - g) / delta + 4.0)
    };
    let hue = if hue < 0.0 { hue + 360.0 } else { hue };
    (hue, sat, light)
}

fn rgb_to_hsl_pub(c: [u8; 3]) -> (f32, f32, f32) {
    rgb_to_hsl(c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0)
}

/// HSL → RGB(0..255 sRGB)。
fn hsl_to_rgb(h: f32, s: f32, l: f32) -> [u8; 3] {
    let h = h.rem_euclid(360.0);
    let s = s.clamp(0.0, 1.0);
    let l = l.clamp(0.0, 1.0);
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = h / 60.0;
    let x = c * (1.0 - (hp % 2.0 - 1.0).abs());
    let (r1, g1, b1) = if hp < 1.0 {
        (c, x, 0.0)
    } else if hp < 2.0 {
        (x, c, 0.0)
    } else if hp < 3.0 {
        (0.0, c, x)
    } else if hp < 4.0 {
        (0.0, x, c)
    } else if hp < 5.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    let m = l - c / 2.0;
    let to = |v: f32| ((v + m).clamp(0.0, 1.0) * 255.0).round() as u8;
    [to(r1), to(g1), to(b1)]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 生成一张纯色/分块 RGBA 测试封面。
    fn solid(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..w * h {
            out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
        out
    }

    fn paint_rect(buf: &mut [u8], w: u32, x0: u32, y0: u32, x1: u32, y1: u32, rgb: [u8; 3]) {
        for y in y0..y1 {
            for x in x0..x1 {
                let at = ((y * w + x) * 4) as usize;
                buf[at..at + 4].copy_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
        }
    }

    #[test]
    fn fallback_is_stillwater_teal_and_apricot() {
        let p = CoverPalette::fallback();
        assert_eq!(p.main, [0x5C, 0xE0, 0xD4]);
        assert_eq!(p.accent, [0xF6, 0xC4, 0x96]);
        assert!(!p.from_cover);
        assert_eq!(cover_palette(None), p);
    }

    #[test]
    fn empty_or_gray_cover_falls_back() {
        assert!(!cover_palette_from_rgba(&[], 0, 0).from_cover);
        let gray = solid(24, 24, [128, 128, 128]);
        let p = cover_palette_from_rgba(&gray, 24, 24);
        assert!(!p.from_cover, "纯灰封面必须回落兜底，不能发灰");
        assert_eq!(p.main, FALLBACK_MAIN);
        // 米白/灰白（S≈0.15 < 0.18）不投票 → 回落兜底。
        let white = solid(16, 16, [238, 236, 232]);
        assert!(
            !cover_palette_from_rgba(&white, 16, 16).from_cover,
            "米白封面也要回落兜底"
        );
    }

    #[test]
    fn teal_dominant_with_warm_accent_is_extracted() {
        // 大面积青瓷 + 一角暖杏（近似示例封面）。
        let mut img = solid(32, 32, [70, 205, 200]);
        paint_rect(&mut img, 32, 22, 0, 32, 12, [235, 175, 120]);
        let p = cover_palette_from_rgba(&img, 32, 32);
        assert!(p.from_cover);
        assert!(
            p.main[1] > p.main[0] && p.main[2] > p.main[0],
            "主色应偏青瓷: {:?}",
            p.main
        );
        assert!(p.accent[0] > p.accent[2] + 40, "辅色应偏暖: {:?}", p.accent);
        // 归一化后的 S/L 落在规定区间。
        let (_, s, l) = rgb_to_hsl_pub(p.main);
        assert!((PALETTE_S_MIN..=PALETTE_S_MAX + 0.02).contains(&s), "main S={s}");
        assert!(
            (PALETTE_L_MIN - 0.02..=PALETTE_L_MAX_MAIN + 0.02).contains(&l),
            "main L={l}"
        );
        let (_, sa, la) = rgb_to_hsl_pub(p.accent);
        assert!((PALETTE_S_MIN..=PALETTE_S_MAX + 0.02).contains(&sa), "accent S={sa}");
        assert!(
            (PALETTE_L_MIN - 0.02..=PALETTE_L_MAX_ACCENT + 0.02).contains(&la),
            "accent L={la}"
        );
    }

    #[test]
    fn near_black_chromatic_cover_is_lifted_not_dropped() {
        // 近黑的深蓝封面：色相保留，主色 L 提到 0.58。
        let img = solid(24, 24, [10, 14, 40]);
        let p = cover_palette_from_rgba(&img, 24, 24);
        assert!(p.from_cover, "近黑但有色的封面不应直接被判灰");
        let (_, _, l) = rgb_to_hsl_pub(p.main);
        assert!((l - NEAR_BLACK_LIFT_L).abs() < 0.04, "近黑提亮后 L={l}");
        let (h, _, _) = rgb_to_hsl_pub(p.main);
        assert!(h > 200.0 && h < 250.0, "近黑提亮要保持色相（深蓝）: h={h}");
    }

    #[test]
    fn single_hue_cover_uses_fallback_accent() {
        let img = solid(24, 24, [70, 205, 200]);
        let p = cover_palette_from_rgba(&img, 24, 24);
        assert!(p.from_cover);
        assert_eq!(p.accent, FALLBACK_ACCENT, "没有 ≥60° 的次强簇时用暖杏兜底");
    }

    #[test]
    fn fallback_wave_stops_match_design_tokens() {
        let p = CoverPalette::fallback();
        let dark = p.wave_stops(true);
        let light = p.wave_stops(false);
        let close = |a: [u8; 3], b: [u8; 3], tol: i32| (0..3).all(|i| (a[i] as i32 - b[i] as i32).abs() <= tol);
        assert!(close(dark[0], [0x68, 0xE4, 0xD7], 14), "dark stop0={:?}", dark[0]);
        assert!(close(dark[1], [0x8A, 0xC0, 0xFF], 18), "dark stop1={:?}", dark[1]);
        assert!(close(dark[2], [0xFF, 0xD3, 0xA2], 14), "dark stop2={:?}", dark[2]);
        assert!(close(light[0], [0x12, 0xA8, 0xA0], 16), "light stop0={:?}", light[0]);
        assert!(close(light[1], [0x3D, 0x8B, 0xE8], 16), "light stop1={:?}", light[1]);
        assert!(close(light[2], [0xDB, 0x9B, 0x60], 16), "light stop2={:?}", light[2]);
    }

    #[test]
    fn lerp_hits_both_ends_and_clamps() {
        let a = CoverPalette::fallback();
        let b = CoverPalette {
            main: [1, 2, 3],
            accent: [4, 5, 6],
            from_cover: true,
        };
        assert_eq!(CoverPalette::lerp(&a, &b, 0.0), a);
        assert_eq!(CoverPalette::lerp(&a, &b, 1.0), b);
        assert_eq!(CoverPalette::lerp(&a, &b, -3.0), a);
        assert_eq!(CoverPalette::lerp(&a, &b, 9.0), b);
    }

    #[test]
    fn hsl_round_trip_is_stable() {
        for c in [
            [0x5C, 0xE0, 0xD4],
            [0xF6, 0xC4, 0x96],
            [0x12, 0xA8, 0xA0],
            [0x68, 0xE4, 0xD7],
            [1, 2, 3],
        ] {
            let (h, s, l) = rgb_to_hsl_pub(c);
            let back = hsl_to_rgb(h, s, l);
            for i in 0..3 {
                assert!((back[i] as i32 - c[i] as i32).abs() <= 1, "{c:?} -> {back:?}");
            }
        }
    }

    #[test]
    fn v21_oklab_lerp_endpoints_exact_and_nan_safe() {
        let a = CoverPalette {
            main: [92, 224, 212],
            accent: [92, 224, 212],
            from_cover: true,
        };
        let b = CoverPalette {
            main: [240, 140, 60],
            accent: [240, 140, 60],
            from_cover: false,
        };
        assert_eq!(CoverPalette::lerp_oklab(&a, &b, -1.0), a);
        assert_eq!(CoverPalette::lerp_oklab(&a, &b, 0.0), a);
        assert_eq!(CoverPalette::lerp_oklab(&a, &b, 1.0), b);
        assert_eq!(CoverPalette::lerp_oklab(&a, &b, 2.0), b);
        assert_eq!(CoverPalette::lerp_oklab(&a, &b, f32::NAN), a);
        assert_eq!(CoverPalette::lerp_oklab(&a, &b, f32::INFINITY), a);
        assert_eq!(CoverPalette::lerp_oklab(&a, &b, f32::NEG_INFINITY), a);
        // from_cover 沿用 lerp 的 t<0.5 规则。
        assert!(CoverPalette::lerp_oklab(&a, &b, 0.49).from_cover);
        assert!(!CoverPalette::lerp_oklab(&a, &b, 0.5).from_cover);
    }

    #[test]
    fn v21_oklab_midpoint_avoids_gray_dip_of_srgb_complementary_mix() {
        // 青瓷 ↔ 暖橙互补色：sRGB 中点发灰偏暗；OKLab 中点在感知空间保持 L 为两端均值且更亮。
        let a = [92u8, 224, 212];
        let b = [240u8, 140, 60];
        let srgb = mix_rgb(a, b, 0.5);
        let oklab = oklab_mix(a, b, 0.5);
        assert_ne!(oklab, srgb, "OKLab 中点不应等于 sRGB 中点");
        let la = srgb_to_oklab(a)[0];
        let lb = srgb_to_oklab(b)[0];
        let lo = srgb_to_oklab(oklab)[0];
        assert!(
            (lo - (la + lb) / 2.0).abs() < 0.01,
            "OKLab 中点 L 应为两端均值：lo={lo} 期望={} ",
            (la + lb) / 2.0
        );
        let luma = |c: [u8; 3]| -> f32 {
            let lin = |v: u8| {
                let s = v as f32 / 255.0;
                if s <= 0.04045 {
                    s / 12.92
                } else {
                    ((s + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2])
        };
        assert!(
            luma(oklab) > luma(srgb) + 0.02,
            "OKLab 中点不应落入 sRGB 中点那种发灰偏暗：oklab={oklab:?} luma={} srgb={srgb:?} luma={}",
            luma(oklab),
            luma(srgb)
        );
    }

    #[test]
    fn v21_oklab_round_trip_recovers_endpoints_within_one_step() {
        for c in [
            [92u8, 224, 212],
            [240, 140, 60],
            [0, 0, 0],
            [255, 255, 255],
            [128, 64, 200],
        ] {
            let lab = srgb_to_oklab(c);
            let back = oklab_to_srgb(lab);
            for i in 0..3 {
                assert!((back[i] as i32 - c[i] as i32).abs() <= 1, "{c:?} -> {back:?}");
            }
        }
    }
}
