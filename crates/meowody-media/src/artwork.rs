// SPDX-License-Identifier: GPL-3.0-only
//! 封面解码与强调色提取（FR-1 / AC-1.2 / AC-1.4）。
//!
//! # 目标尺寸
//!
//! 封面在布局里是**短边正方形**（§5.2），144 dpi 下是 72×72 Px。解码时直接
//! `resize_exact` 到目标尺寸（一次），**不留黑边、不拉伸**（AC-1.2）：
//! 源图非正方形时按「中心裁成正方形再缩放」，而不是拉伸。
//!
//! # 强调色
//!
//! 照 AF-Media-Bar 的 `ArtworkAccentExtractor` **思路**（主色量化）自写：
//! 把缩略图按 4×4 网格采样、按 HSV 饱和度加权投票、排除过暗/过亮的颜色，
//! 取票数最高的桶的代表色。**不是**复制它的代码。

use image::{DynamicImage, imageops::FilterType};

use crate::snapshot::Artwork;

/// 解码错误。
#[derive(Debug)]
pub enum ArtworkError {
    /// `image` crate 解码失败。
    Decode(String),
    /// 缩放后的缓冲区尺寸不符（内部一致性错误）。
    Inconsistent,
    /// 目标尺寸为 0。
    EmptyTarget,
}

impl std::fmt::Display for ArtworkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Decode(m) => write!(f, "封面解码失败：{m}"),
            Self::Inconsistent => write!(f, "封面缓冲区尺寸不一致"),
            Self::EmptyTarget => write!(f, "目标尺寸为 0"),
        }
    }
}

impl std::error::Error for ArtworkError {}

/// 把任意图片字节解码、居中裁方、缩放到 `size × size`，并提取强调色。
///
/// `size` 一般传 `px_from_epx(SHORT_EDGE_EPX, dpi)`（布局给的短边）。
pub fn decode(data: &[u8], size: u32) -> Result<Artwork, ArtworkError> {
    if size == 0 {
        return Err(ArtworkError::EmptyTarget);
    }
    let img = image::load_from_memory(data).map_err(|e| ArtworkError::Decode(e.to_string()))?;
    let squared = center_square(img);
    let scaled = squared.resize_exact(size, size, FilterType::Triangle);
    let rgba = scaled.to_rgba8();
    let pixels = rgba.into_raw();
    if pixels.len() != (size as usize) * (size as usize) * 4 {
        return Err(ArtworkError::Inconsistent);
    }
    let accent = extract_accent(&pixels, size, size);
    Ok(Artwork {
        width: size,
        height: size,
        rgba: pixels,
        accent,
    })
}

/// 居中裁成正方形（非正方形源图不拉伸，AC-1.2「不拉伸、不留黑边」）。
fn center_square(img: DynamicImage) -> DynamicImage {
    let (w, h) = (img.width(), img.height());
    if w == h {
        return img;
    }
    let side = w.min(h);
    let x = (w - side) / 2;
    let y = (h - side) / 2;
    img.crop_imm(x, y, side, side)
}

/// 从 RGBA 像素里提取强调色（主色量化）。
///
/// # 算法
///
/// 1. 按 4×4 网格（最多 16×16 个采样点）均匀采样；
/// 2. 每个采样点转 HSL，跳过「太暗」（L<0.15）与「太灰」（S<0.15）；
/// 3. 按色相 30° 一档投票，票权 = 饱和度 × 亮度权重（亮度在 0.5 附近权重最高）；
/// 4. 取票数最高的档，用该档所有像素的**平均值**作为强调色；
/// 5. 没有任何合格像素时退化为「整体平均色」，再不行用中性灰。
fn extract_accent(rgba: &[u8], width: u32, height: u32) -> [u8; 3] {
    const BUCKETS: usize = 12; // 30° 一档
    let mut votes = [0f64; BUCKETS];
    let mut sums = [[0f64; 3]; BUCKETS];

    let step_x = (width as usize / 16).max(1);
    let step_y = (height as usize / 16).max(1);
    let mut total = [0f64; 3];
    let mut total_n = 0f64;

    for y in (0..height as usize).step_by(step_y) {
        for x in (0..width as usize).step_by(step_x) {
            let at = (y * width as usize + x) * 4;
            if at + 3 >= rgba.len() {
                continue;
            }
            if rgba[at + 3] < 128 {
                continue; // 透明像素不参与
            }
            let (r, g, b) = (
                rgba[at] as f64 / 255.0,
                rgba[at + 1] as f64 / 255.0,
                rgba[at + 2] as f64 / 255.0,
            );
            total[0] += r;
            total[1] += g;
            total[2] += b;
            total_n += 1.0;

            let (hue, sat, light) = rgb_to_hsl(r, g, b);
            if light < 0.15 || sat < 0.15 {
                continue;
            }
            // 亮度权重：0.5 附近最高
            let weight = sat * (1.0 - (light - 0.5).abs() * 2.0).max(0.05);
            let bucket = ((hue / 30.0).floor() as usize).min(BUCKETS - 1);
            votes[bucket] += weight;
            sums[bucket][0] += r * weight;
            sums[bucket][1] += g * weight;
            sums[bucket][2] += b * weight;
        }
    }

    let (best, best_votes) = votes
        .iter()
        .enumerate()
        .fold((0usize, 0f64), |acc, (i, v)| if *v > acc.1 { (i, *v) } else { acc });

    if best_votes > 0.0 {
        let w = best_votes;
        let clamp = |x: f64| (x / w * 255.0).round().clamp(0.0, 255.0) as u8;
        return [clamp(sums[best][0]), clamp(sums[best][1]), clamp(sums[best][2])];
    }

    // 退化：整体平均
    if total_n > 0.0 {
        let clamp = |x: f64| (x / total_n * 255.0).round().clamp(0.0, 255.0) as u8;
        return [clamp(total[0]), clamp(total[1]), clamp(total[2])];
    }
    [128, 128, 128]
}

/// RGB → HSL。输入输出都是 0..1（色相是 0..360）。
fn rgb_to_hsl(r: f64, g: f64, b: f64) -> (f64, f64, f64) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let light = (max + min) / 2.0;
    let delta = max - min;
    if delta <= f64::EPSILON {
        return (0.0, 0.0, light);
    }
    let sat = if light > 0.5 {
        delta / (2.0 - max - min)
    } else {
        delta / (max + min)
    };
    let hue = if (max - r).abs() < f64::EPSILON {
        60.0 * (((g - b) / delta) % 6.0)
    } else if (max - g).abs() < f64::EPSILON {
        60.0 * ((b - r) / delta + 2.0)
    } else {
        60.0 * ((r - g) / delta + 4.0)
    };
    let hue = if hue < 0.0 { hue + 360.0 } else { hue };
    (hue, sat, light)
}

/// 交叉淡入的过渡帧数（P1-5；批次 5 按设计稿改为 3 帧 ≈ 150 ms @ 20 Hz，对应「约 160ms 交叉淡化」）。
///
/// 为什么不再加长（AF 原方案 440 ms）：
/// 48×48 的圆盘上，长于 200 ms 的淡入会被读成「卡了一下」而不是「过渡」。
pub const COVER_FADE_FRAMES: u32 = 3;

/// 过渡开始后的最短可见帧数（8 帧 = 400 ms @ 20 Hz）。
///
/// 快进连切时若每帧都重开过渡，画面会一直停在低 mix 上「频闪」；
/// 8 帧之内不接受新的过渡起点，只替换目标图。
pub const COVER_MIN_VISIBLE_FRAMES: u32 = 8;

/// 交叉淡入的进度缓动：`1 − (1 − t)³`（快起缓收）。
///
/// 对应 AF 的 `cubic-bezier(.16,1,.3,1)` 在 t 上的近似手感。
/// 入参出参都夹到 `0..=1`；`NaN` 当 0（宁可不动也不要画崩）。
pub fn cover_fade_ease(t: f32) -> f32 {
    // 统一走 meowody-core::eases::out_cubic（保留旧函数名作为 ULP 锁点薄别名）。
    meowody_core::out_cubic(t)
}

/// 按 `mix` 把两张封面像素逐通道混合（P1-5）。
///
/// `mix = 0` ⇒ 全 `from`；`mix = 1` ⇒ 全 `to`。逐通道四舍五入。
///
/// # 为什么在 CPU 侧混，而不是 GPU 双纹理
///
/// 封面是 48×48（96 dpi）/ 72×72（144 dpi）：一次混合 36 KB 左右，
/// 一首歌只发生 1–2 次、每次 4 帧 —— 总内存带宽不到 300 KB，
/// 而 GPU 方案要动绑定组布局、多一张纹理、多一个 shader 分支。
/// 更关键的是「两张图用同一角度各自采样再 mix」这条约束：
/// 圆盘遮罩是旋转不变的，所以**先混像素再转**与**先转再混**等价，
/// CPU 侧混合天然满足它，且能在没有 GPU 的环境里单测。
///
/// 长度不一致时返回 `to` 的副本（宁可硬切也不越界读）。
pub fn blend_cover(from: &[u8], to: &[u8], mix: f32) -> Vec<u8> {
    if from.len() != to.len() {
        return to.to_vec();
    }
    let m = if mix.is_finite() { mix.clamp(0.0, 1.0) } else { 0.0 };
    if m <= 0.0 {
        return from.to_vec();
    }
    if m >= 1.0 {
        return to.to_vec();
    }
    let inv = 1.0 - m;
    let mut out = Vec::with_capacity(to.len());
    for (a, b) in from.iter().zip(to.iter()) {
        let v = *a as f32 * inv + *b as f32 * m;
        out.push(v.round().clamp(0.0, 255.0) as u8);
    }
    out
}

/// 用已解码的 RGBA 字节直接构造一张封面（P1-5 交叉淡入的「当前混合结果」用）。
///
/// 交叉淡入重开时，起点要取「此刻屏幕上实际显示的那一帧」而不是上一张目标图，
/// 否则重开瞬间会往回跳一帧。混合结果需要能存成 [`Artwork`] 继续当 `from`。
/// `accent` 由调用方给（淡入场景里通常取目标图的强调色）。
pub fn artwork_from_rgba(width: u32, height: u32, rgba: Vec<u8>, accent: [u8; 3]) -> Artwork {
    Artwork {
        width,
        height,
        rgba,
        accent,
    }
}

/// 生成「无封面」时用的占位图（AC-1.4：不出现空白方块）。
///
/// 画一个圆角矩形底 + 一个音符符号（用像素画，不依赖字体）。
pub fn placeholder(size: u32) -> Artwork {
    let size = size.max(1);
    let mut rgba = vec![0u8; (size as usize) * (size as usize) * 4];
    let c = size as f32;
    // 背景：深灰圆角方块
    for y in 0..size {
        for x in 0..size {
            let dx = (x as f32 + 0.5) - c / 2.0;
            let dy = (y as f32 + 0.5) - c / 2.0;
            let in_square = dx.abs() < c / 2.0 - 1.0 && dy.abs() < c / 2.0 - 1.0;
            if !in_square {
                continue;
            }
            let at = ((y * size + x) * 4) as usize;
            rgba[at] = 0x33;
            rgba[at + 1] = 0x33;
            rgba[at + 2] = 0x38;
            rgba[at + 3] = 0xFF;
        }
    }
    // 音符：一个实心圆 + 一根竖线（简化的八分音符）
    let note_r = (c * 0.13).max(1.5);
    let cx = c * 0.38;
    let cy = c * 0.68;
    let stem_x = (c * 0.48) as u32;
    for y in 0..size {
        for x in 0..size {
            let dx = (x as f32 + 0.5) - cx;
            let dy = (y as f32 + 0.5) - cy;
            let in_head = (dx * dx + dy * dy).sqrt() <= note_r;
            let in_stem = x >= stem_x
                && x < stem_x + (c * 0.04).max(1.0) as u32
                && (y as f32) > c * 0.25
                && (y as f32) < c * 0.70;
            if in_head || in_stem {
                let at = ((y * size + x) * 4) as usize;
                rgba[at] = 0xC8;
                rgba[at + 1] = 0xC8;
                rgba[at + 2] = 0xD0;
                rgba[at + 3] = 0xFF;
            }
        }
    }
    Artwork {
        width: size,
        height: size,
        rgba,
        accent: [0x60, 0x70, 0x90],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 生成一张纯色 PNG 用于测试（不引入额外依赖）。
    fn solid_png(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let img = image::RgbImage::from_fn(w, h, |_, _| image::Rgb(rgb));
            let dynimg = DynamicImage::ImageRgb8(img);
            let mut cursor = std::io::Cursor::new(&mut buf);
            dynimg.write_to(&mut cursor, image::ImageFormat::Png).unwrap();
        }
        buf
    }

    #[test]
    fn decode_returns_square_of_requested_size() {
        let png = solid_png(80, 40, [200, 40, 40]);
        let art = decode(&png, 72).expect("decode");
        assert_eq!((art.width, art.height), (72, 72));
        assert_eq!(art.rgba.len(), 72 * 72 * 4);
        assert!(art.is_consistent());
    }

    /// AC-1.2：不拉伸 —— 非正方形源图裁成正方形后再缩放，不能变形。
    /// 用「左半红右半蓝」的横图验证：裁方后应该只剩左边（红）或右边（蓝），不是混合。
    #[test]
    fn non_square_is_center_cropped_not_stretched() {
        let w = 100u32;
        let h = 40u32;
        let mut buf = Vec::new();
        {
            let img = image::RgbImage::from_fn(w, h, |x, _| {
                if x < w / 2 {
                    image::Rgb([255, 0, 0])
                } else {
                    image::Rgb([0, 0, 255])
                }
            });
            let dynimg = DynamicImage::ImageRgb8(img);
            let mut cursor = std::io::Cursor::new(&mut buf);
            dynimg.write_to(&mut cursor, image::ImageFormat::Png).unwrap();
        }
        let art = decode(&buf, 40).expect("decode");
        // 居中裁成 40×40：x∈[30,70)，左 20 列红、右 20 列蓝
        let px = |x: u32, y: u32| -> [u8; 4] {
            let at = ((y * 40 + x) * 4) as usize;
            [art.rgba[at], art.rgba[at + 1], art.rgba[at + 2], art.rgba[at + 3]]
        };
        let left = px(5, 20);
        let right = px(34, 20);
        assert!(left[0] > 200 && left[2] < 60, "左侧应偏红：{left:?}");
        assert!(right[2] > 200 && right[0] < 60, "右侧应偏蓝：{right:?}");
    }

    #[test]
    fn zero_size_is_error() {
        let png = solid_png(10, 10, [1, 2, 3]);
        assert!(matches!(decode(&png, 0), Err(ArtworkError::EmptyTarget)));
    }

    #[test]
    fn bad_bytes_are_decode_error() {
        let e = decode(b"not an image at all", 32);
        assert!(matches!(e, Err(ArtworkError::Decode(_))));
    }

    /// 强调色：纯红图应该抽出偏红的颜色。
    #[test]
    fn accent_of_red_image_is_red_dominant() {
        let png = solid_png(64, 64, [220, 30, 30]);
        let art = decode(&png, 32).expect("decode");
        assert!(art.accent[0] > art.accent[1], "红分量应最大：{:?}", art.accent);
        assert!(art.accent[0] > art.accent[2], "红分量应最大：{:?}", art.accent);
    }

    /// 灰色图没有合格彩色像素 → 退化为整体平均（仍是灰）。
    #[test]
    fn accent_of_gray_image_falls_back_to_average() {
        let png = solid_png(64, 64, [128, 128, 128]);
        let art = decode(&png, 32).expect("decode");
        let [r, g, b] = art.accent;
        assert!(
            (r as i16 - g as i16).abs() <= 2 && (g as i16 - b as i16).abs() <= 2,
            "应是中性灰：{r},{g},{b}"
        );
        assert!(r > 100 && r < 160, "应接近 128：{r}");
    }

    /// AC-1.4：占位符必须有非透明像素（不能是空白方块）。
    #[test]
    fn ac_1_4_placeholder_is_not_blank() {
        let p = placeholder(72);
        assert_eq!((p.width, p.height), (72, 72));
        assert!(p.is_consistent());
        let opaque = p.rgba.chunks(4).filter(|c| c[3] == 0xFF).count();
        assert!(opaque > 1000, "占位符不透明像素太少：{opaque}");
    }

    #[test]
    fn placeholder_size_one_does_not_panic() {
        let p = placeholder(1);
        assert_eq!(p.rgba.len(), 4);
    }

    #[test]
    fn rgb_to_hsl_known_values() {
        let (h, s, l) = rgb_to_hsl(1.0, 0.0, 0.0);
        assert!((h - 0.0).abs() < 1e-6 && (s - 1.0).abs() < 1e-6 && (l - 0.5).abs() < 1e-6);
        let (h2, s2, l2) = rgb_to_hsl(0.0, 1.0, 0.0);
        assert!((h2 - 120.0).abs() < 1e-6 && (s2 - 1.0).abs() < 1e-6 && (l2 - 0.5).abs() < 1e-6);
        let (h3, s3, l3) = rgb_to_hsl(0.0, 0.0, 1.0);
        assert!((h3 - 240.0).abs() < 1e-6 && (s3 - 1.0).abs() < 1e-6 && (l3 - 0.5).abs() < 1e-6);
        let (_h4, s4, _l4) = rgb_to_hsl(0.5, 0.5, 0.5);
        assert!(s4 < 1e-6);
    }

    // ---- P1-5 封面交叉淡入 ----
    #[test]
    fn cover_fade_ease_is_monotone_and_at_the_ends() {
        let t = [0.0, 0.25, 0.5, 0.75, 1.0];
        let v = [0.0, 0.578125, 0.875, 0.984375, 1.0];
        for (a, b) in t.iter().zip(v.iter()) {
            let got = cover_fade_ease(*a);
            assert!((got - *b).abs() < 1e-6, "t={a} got={got} want={b}");
        }
        // 出参夹到 [0,1]；NaN 当 0
        assert_eq!(cover_fade_ease(-0.3), 0.0);
        assert_eq!(cover_fade_ease(2.0), 1.0);
        assert_eq!(cover_fade_ease(f32::NAN), 0.0);
    }
    #[test]
    fn cover_fade_ease_is_ease_out_not_linear() {
        // 证伪锚点：把 ease 改成线性 t，本测试红。
        // 线性下中点应是 0.5；ease-out 下应显著大于 0.5。
        let mid = cover_fade_ease(0.5);
        assert!(mid > 0.80 && mid < 0.90, "ease-out 中点应快起缓收，got={mid}");
    }
    #[test]
    fn blend_cover_at_the_ends() {
        let from = [10u8, 20, 30, 255];
        let to = [90u8, 100, 110, 255];
        let zero = blend_cover(&from, &to, 0.0);
        assert_eq!(zero, from);
        let one = blend_cover(&from, &to, 1.0);
        assert_eq!(one, to);
        assert_eq!(blend_cover(&from, &to, -1.0), from);
        assert_eq!(blend_cover(&from, &to, 2.0), to);
        assert_eq!(blend_cover(&from, &to, f32::NAN), from);
    }
    #[test]
    fn blend_cover_interpolates_channels() {
        let from = [10u8, 20, 30, 255];
        let to = [90u8, 100, 110, 255];
        let got = blend_cover(&from, &to, 0.5);
        // 四舍五入：10*0.5+90*0.5=50；20→60；30→70；255→255
        assert_eq!(&got[..4], &[50, 60, 70, 255]);
    }
    #[test]
    fn blend_cover_mismatched_lengths_returns_to() {
        let from = [1u8, 2, 3, 4];
        let to = [9u8, 8, 7, 6, 5];
        assert_eq!(blend_cover(&from, &to, 0.5), to);
    }
    #[test]
    fn blend_cover_rounds_to_nearest() {
        // 0.25 混合 10→90：10*0.75 + 90*0.25 = 30.0，四舍五入到 30
        let from = [10u8];
        let to = [90u8];
        assert_eq!(blend_cover(&from, &to, 0.25), [30]);
    }
}
