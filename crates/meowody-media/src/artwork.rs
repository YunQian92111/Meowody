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
//!
//! # 资源限额
//!
//! 解码前通过 [`image::Limits`] 收紧资源上限：单边最大 [`MAX_ARTWORK_DECODE_DIM`]
//! （4096 px）、解码期最大分配 [`MAX_ARTWORK_DECODE_ALLOC`]（64 MiB）。超限图片
//! （超宽/超高图、声明尺寸巨大的解压炸弹）在按声明尺寸分配整张位图之前就返回
//! [`ArtworkError::Decode`]。
//!
//! 限额数值与「先设限额再 `decode()`」的做法参考 AF-Desktop（GPL-3.0-only，
//! <https://github.com/af-desktop/AF-Desktop>，commit `4551aff`，版权归 AmorFate
//! 及贡献者）的 `apps/af-runtime/src/smtc_worker.rs:45-47,804-808`。这里只沿用其
//! 限额思路，**不**搬它的 `#181818` 铺底或 JPEG 重编码路径：Meowody 封面保持
//! RGBA8，透明通道原样保留，不给透明像素铺底色。

use image::{DynamicImage, ImageReader, Limits, imageops::FilterType};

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

/// 封面解码的单边最大像素数（宽、高分别限制）。
///
/// 参考 af-desktop/AF-Desktop commit `4551aff`
/// （`apps/af-runtime/src/smtc_worker.rs:45-47` 的 `MAX_ARTWORK_DECODE_DIM`）。
pub const MAX_ARTWORK_DECODE_DIM: u32 = 4096;

/// 单次封面解码允许的最大分配字节数（64 MiB）。
///
/// 参考 af-desktop/AF-Desktop commit `4551aff`
/// （`apps/af-runtime/src/smtc_worker.rs:45-47` 的 `MAX_ARTWORK_DECODE_ALLOC`）。
pub const MAX_ARTWORK_DECODE_ALLOC: u64 = 64 * 1024 * 1024;

/// 把任意图片字节解码、居中裁方、缩放到 `size × size`，并提取强调色。
///
/// `size` 一般传 `px_from_epx(SHORT_EDGE_EPX, dpi)`（布局给的短边）。
///
/// 解码前先设资源限额（见 `decode_with_limits`），超限一律映射为
/// [`ArtworkError::Decode`]。输出始终是 RGBA8，透明通道原样保留，不铺任何底色。
pub fn decode(data: &[u8], size: u32) -> Result<Artwork, ArtworkError> {
    if size == 0 {
        return Err(ArtworkError::EmptyTarget);
    }
    let img = decode_with_limits(data)?;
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

/// 带资源限额的格式嗅探 + 解码。
///
/// 与原先的 `image::load_from_memory` 等价（它本身就是
/// `ImageReader::new(Cursor::new(data)).with_guessed_format()?.decode()?`），
/// 只是在 `decode()` 前通过 `reader.limits(..)` 设上 [`image::Limits`]：
/// 宽、高各不超过 [`MAX_ARTWORK_DECODE_DIM`]，解码期分配不超过
/// [`MAX_ARTWORK_DECODE_ALLOC`]。
///
/// 限额设置方式参考 af-desktop/AF-Desktop commit `4551aff`
/// （`apps/af-runtime/src/smtc_worker.rs:804-808`：`image::Limits::default()`
/// 后逐项收紧再 `reader.limits(limits)`）。`image::Limits` 是 `#[non_exhaustive]`，
/// 所以同样用字段赋值而不是结构体字面量。只借限额思路，不借其铺底/重编码。
fn decode_with_limits(data: &[u8]) -> Result<DynamicImage, ArtworkError> {
    let mut reader = ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .map_err(|e| ArtworkError::Decode(e.to_string()))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_ARTWORK_DECODE_DIM);
    limits.max_image_height = Some(MAX_ARTWORK_DECODE_DIM);
    limits.max_alloc = Some(MAX_ARTWORK_DECODE_ALLOC);
    reader.limits(limits);
    reader.decode().map_err(|e| ArtworkError::Decode(e.to_string()))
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

/// 无封面占位图的图形造型（透明底、单色矢量绘制）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaceholderGlyph {
    /// 眠猫线稿：猫脸闭合轮廓 + 两道闭眼弧线 + 小鼻。
    SleepCat,
    /// 猫脸剪影：平滑猫耳与脸颊实心轮廓，圆眼镂空。
    CatHead,
    /// 头戴耳机：圆弧头梁 + 双侧圆角耳罩（内侧镂空）。
    Headphones,
}

/// 当前选用的占位图造型（切换方案只改这一处常量）。
pub const PLACEHOLDER_GLYPH: PlaceholderGlyph = PlaceholderGlyph::SleepCat;

/// 生成「无封面」时用的占位图（AC-1.4：不出现空白方块）。
///
/// 画的是**透明底 + 单色图形**：
/// - `dark = true`（深色任务栏）：画浅银白渐变图形；
/// - `dark = false`（浅色任务栏）：画深墨灰渐变图形。
///
/// 像素按**预乘 alpha** 写入：封面着色器（`mode = 1`）直接输出
/// `tex.rgb * tint * a, tex.a * a`，而管线是 `PREMULTIPLIED_ALPHA_BLENDING`，
/// 所以透明像素必须为 `(0, 0, 0, 0)`，半透明边缘的 RGB 也要乘过覆盖率。
pub fn placeholder(size: u32, dark: bool) -> Artwork {
    placeholder_with_glyph(size, dark, PLACEHOLDER_GLYPH)
}

/// 指定造型生成占位图（`placeholder` 的实现入口，便于预览全部候选造型）。
pub fn placeholder_with_glyph(size: u32, dark: bool, glyph: PlaceholderGlyph) -> Artwork {
    let size = size.max(1);
    let c = size as f32;
    let mut rgba = vec![0u8; (size as usize) * (size as usize) * 4];

    // 预生成矢量骨架（0..1 归一化坐标），逐像素只求 SDF，不依赖字体或图片文件。
    let geom = GlyphGeometry::build(glyph);

    for y in 0..size {
        let py = (y as f32 + 0.5) / c;
        for x in 0..size {
            let px = (x as f32 + 0.5) / c;
            let sd = geom.signed_distance(px, py);
            let cov = (0.5 - sd * c).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue; // 保持 (0,0,0,0) 透明
            }
            // 纵向单色渐变：深色任务栏浅银白，浅色任务栏深墨灰
            let (top, bot) = if dark {
                ([255.0_f32, 255.0, 255.0], [0xD9 as f32, 0xDE as f32, 0xE8 as f32])
            } else {
                (
                    [0x32 as f32, 0x38 as f32, 0x46 as f32],
                    [0x16 as f32, 0x19 as f32, 0x22 as f32],
                )
            };
            let t = py.clamp(0.0, 1.0);
            let at = ((y * size + x) * 4) as usize;
            for (out_byte, (&tc, &bc)) in rgba[at..at + 3].iter_mut().zip(top.iter().zip(bot.iter())) {
                let straight = tc + (bc - tc) * t;
                // 预乘：RGB 乘覆盖率
                *out_byte = (straight * cov).round().clamp(0.0, 255.0) as u8;
            }
            rgba[at + 3] = (255.0 * cov).round().clamp(0.0, 255.0) as u8;
        }
    }

    Artwork {
        width: size,
        height: size,
        rgba,
        accent: [0x60, 0x70, 0x90],
    }
}

struct GlyphGeometry {
    glyph: PlaceholderGlyph,
    cat_poly: Vec<(f32, f32)>,
    left_eye_arc: Vec<(f32, f32)>,
    right_eye_arc: Vec<(f32, f32)>,
    nose_tri: [(f32, f32); 3],
}

fn push_cubic(out: &mut Vec<(f32, f32)>, p0: (f32, f32), p1: (f32, f32), p2: (f32, f32), p3: (f32, f32), steps: usize) {
    for i in 1..=steps {
        let t = i as f32 / steps as f32;
        let u = 1.0 - t;
        let x = u * u * u * p0.0 + 3.0 * u * u * t * p1.0 + 3.0 * u * t * t * p2.0 + t * t * t * p3.0;
        let y = u * u * u * p0.1 + 3.0 * u * u * t * p1.1 + 3.0 * u * t * t * p2.1 + t * t * t * p3.1;
        out.push((x, y));
    }
}

fn push_quad(out: &mut Vec<(f32, f32)>, p0: (f32, f32), p1: (f32, f32), p2: (f32, f32), steps: usize) {
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let u = 1.0 - t;
        let x = u * u * p0.0 + 2.0 * u * t * p1.0 + t * t * p2.0;
        let y = u * u * p0.1 + 2.0 * u * t * p1.1 + t * t * p2.1;
        out.push((x, y));
    }
}

/// 右半猫脸三次贝塞尔轮廓（从顶部两耳之间的谷底到下巴中心），镜像得完整猫头。
fn cat_half_curve() -> Vec<(f32, f32)> {
    let mut half = vec![(0.5, 0.388)];
    push_cubic(
        &mut half,
        (0.5, 0.388),
        (0.575, 0.388),
        (0.695, 0.205),
        (0.770, 0.168),
        32,
    );
    push_cubic(
        &mut half,
        (0.770, 0.168),
        (0.802285, 0.152073),
        (0.845, 0.455),
        (0.870, 0.580),
        40,
    );
    push_cubic(
        &mut half,
        (0.870, 0.580),
        (0.882, 0.705),
        (0.665, 0.798),
        (0.5, 0.798),
        40,
    );
    half
}

fn transform_poly(pts: &[(f32, f32)], scale: f32, cx: f32, cy: f32) -> Vec<(f32, f32)> {
    pts.iter()
        .map(|&(x, y)| (cx + (x - 0.5) * scale, cy + (y - 0.5) * scale))
        .collect()
}

impl GlyphGeometry {
    fn build(glyph: PlaceholderGlyph) -> Self {
        let base_half = cat_half_curve();
        let mut base_full = base_half.clone();
        if base_half.len() > 2 {
            for &(x, y) in base_half[1..base_half.len() - 1].iter().rev() {
                base_full.push((1.0 - x, y));
            }
        }

        // P3 猫脸剪影：scale=0.74, 中心 (0.5, 0.52)
        let cat_poly = transform_poly(&base_full, 0.74, 0.5, 0.52);

        let make_eye_arc = |ex: f32| -> Vec<(f32, f32)> {
            let cx_e = 0.5 + (ex - 0.5) * 0.78;
            let cy_e = 0.525 + (0.575 - 0.5) * 0.78;
            let mut v = Vec::new();
            push_quad(
                &mut v,
                (cx_e - 0.036, cy_e - 0.016),
                (cx_e, cy_e + 0.020),
                (cx_e + 0.036, cy_e - 0.016),
                24,
            );
            v
        };
        let left_eye_arc = make_eye_arc(0.385);
        let right_eye_arc = make_eye_arc(0.615);

        let nx = 0.5_f32;
        let ny = 0.525 + (0.665 - 0.5) * 0.78;
        let nr = 0.019 * 0.78;
        let nose_tri = [
            (nx - nr, ny - nr * 0.55),
            (nx + nr, ny - nr * 0.55),
            (nx, ny + nr * 0.85),
        ];

        // cat_poly 复用同一个字段：SleepCat 存描边用的外轮廓（scale 0.78），CatHead 存实心剪影（scale 0.74）。
        let cat_poly = if glyph == PlaceholderGlyph::SleepCat {
            transform_poly(&base_full, 0.78, 0.5, 0.525)
        } else {
            cat_poly
        };

        Self {
            glyph,
            cat_poly,
            left_eye_arc,
            right_eye_arc,
            nose_tri,
        }
    }

    fn signed_distance(&self, px: f32, py: f32) -> f32 {
        match self.glyph {
            PlaceholderGlyph::SleepCat => {
                let sw_half = 0.033 * 0.5;
                let outline_sd = polyline_sd(px, py, &self.cat_poly, true).abs() - sw_half;
                let e1 = polyline_sd(px, py, &self.left_eye_arc, false) - 0.0155;
                let e2 = polyline_sd(px, py, &self.right_eye_arc, false) - 0.0155;
                let tri_sd = triangle_sd(px, py, self.nose_tri[0], self.nose_tri[1], self.nose_tri[2]) - 0.002;
                outline_sd.min(e1).min(e2).min(tri_sd)
            }
            PlaceholderGlyph::CatHead => {
                let s = 0.74;
                let cx = 0.5;
                let cy = 0.52;
                let map = |x: f32, y: f32| (cx + (x - 0.5) * s, cy + (y - 0.5) * s);
                let body = polygon_sd_closed(px, py, &self.cat_poly);
                let (ex1, ey1) = map(0.382, 0.575);
                let (ex2, ey2) = map(0.618, 0.575);
                let e1 = ellipse_sd(px, py, ex1, ey1, 0.033 * s, 0.043 * s);
                let e2 = ellipse_sd(px, py, ex2, ey2, 0.033 * s, 0.043 * s);
                body.max(-e1).max(-e2)
            }
            PlaceholderGlyph::Headphones => {
                let cx = 0.5_f32;
                let cy = 0.545_f32;
                let radius = 0.265_f32;
                let r = ((px - cx) * (px - cx) + (py - cy) * (py - cy)).sqrt();
                let band = ((r - radius).abs() - 0.052 * 0.5).max(py - (cy + 0.005));
                let mut cups_sd = f32::MAX;
                for sx in [-1.0_f32, 1.0] {
                    let sxc = 0.5 + sx * radius;
                    let outer = rrect_sd(px, py, sxc, 0.585, 0.084, 0.132, 0.075);
                    let inner = rrect_sd(px, py, sxc, 0.585, 0.040, 0.084, 0.038);
                    let shell = outer.max(-inner);
                    cups_sd = cups_sd.min(shell);
                }
                band.min(cups_sd)
            }
        }
    }
}

fn rrect_sd(px: f32, py: f32, cx: f32, cy: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hw - r);
    let qy = (py - cy).abs() - (hh - r);
    qx.max(qy).min(0.0) + qx.max(0.0).hypot(qy.max(0.0)) - r
}

fn ellipse_sd(px: f32, py: f32, cx: f32, cy: f32, rx: f32, ry: f32) -> f32 {
    let k = ((px - cx) / rx).hypot((py - cy) / ry);
    (k - 1.0) * rx.min(ry)
}

fn seg_dist_sq(px: f32, py: f32, x1: f32, y1: f32, x2: f32, y2: f32) -> f32 {
    let vx = x2 - x1;
    let vy = y2 - y1;
    let wx = px - x1;
    let wy = py - y1;
    let len2 = vx * vx + vy * vy;
    let t = if len2 > 1e-12 {
        ((wx * vx + wy * vy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = wx - t * vx;
    let dy = wy - t * vy;
    dx * dx + dy * dy
}

/// 点到折线的最短距离（`closed = true` 时首尾相连）。
fn polyline_sd(px: f32, py: f32, pts: &[(f32, f32)], closed: bool) -> f32 {
    let n = pts.len();
    if n == 0 {
        return 1.0;
    }
    if n == 1 {
        return (px - pts[0].0).hypot(py - pts[0].1);
    }
    let segs = if closed { n } else { n - 1 };
    let mut best = f32::MAX;
    for i in 0..segs {
        let (x1, y1) = pts[i];
        let (x2, y2) = pts[(i + 1) % n];
        let d2 = seg_dist_sq(px, py, x1, y1, x2, y2);
        if d2 < best {
            best = d2;
        }
    }
    best.sqrt()
}

/// 闭合多边形有符号距离（内负外正），单次遍历同时算内外与最近边距离。
fn polygon_sd_closed(px: f32, py: f32, poly: &[(f32, f32)]) -> f32 {
    let n = poly.len();
    if n < 3 {
        return 1.0;
    }
    let mut min_d2 = f32::MAX;
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let (x1, y1) = poly[i];
        let (x2, y2) = poly[j];
        let d2 = seg_dist_sq(px, py, x1, y1, x2, y2);
        if d2 < min_d2 {
            min_d2 = d2;
        }
        if (y1 > py) != (y2 > py) {
            let x_cross = x1 + (py - y1) * (x2 - x1) / (y2 - y1);
            if px < x_cross {
                inside = !inside;
            }
        }
        j = i;
    }
    let d = min_d2.sqrt();
    if inside { -d } else { d }
}

fn triangle_sd(px: f32, py: f32, a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> f32 {
    let cross = |ax: f32, ay: f32, bx: f32, by: f32, cx: f32, cy: f32| (bx - ax) * (cy - ay) - (by - ay) * (cx - ax);
    let d1 = cross(a.0, a.1, b.0, b.1, px, py);
    let d2 = cross(b.0, b.1, c.0, c.1, px, py);
    let d3 = cross(c.0, c.1, a.0, a.1, px, py);
    let inside = !((d1 < 0.0 || d2 < 0.0 || d3 < 0.0) && (d1 > 0.0 || d2 > 0.0 || d3 > 0.0));
    let d = seg_dist_sq(px, py, a.0, a.1, b.0, b.1)
        .min(seg_dist_sq(px, py, b.0, b.1, c.0, c.1))
        .min(seg_dist_sq(px, py, c.0, c.1, a.0, a.1))
        .sqrt();
    if inside { -d } else { d }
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

    /// 把任意 RGBA 图编码成 PNG 字节（透明通道/限额夹具用）。
    fn rgba_png(img: image::RgbaImage) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let dynimg = DynamicImage::ImageRgba8(img);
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

    /// 限额 1/4：超宽或超高的 PNG 在按声明尺寸分配整张位图之前就被拒绝，不 panic。
    /// 4097×8 / 8×4097 的纯色 PNG 压缩后只有几 KB，夹具本身很小。
    #[test]
    fn oversized_dimension_png_is_rejected_by_decode_limits() {
        assert_eq!(MAX_ARTWORK_DECODE_DIM, 4096);
        assert_eq!(MAX_ARTWORK_DECODE_ALLOC, 64 * 1024 * 1024);

        let wide = rgba_png(image::RgbaImage::from_pixel(4097, 8, image::Rgba([200, 40, 40, 255])));
        let tall = rgba_png(image::RgbaImage::from_pixel(8, 4097, image::Rgba([40, 200, 40, 255])));
        for (name, png) in [("超宽 4097×8", &wide), ("超高 8×4097", &tall)] {
            let err = decode(png, 72).expect_err(&format!("{name} 应被限额拒绝"));
            assert!(
                matches!(err, ArtworkError::Decode(_)),
                "{name} 应映射为 ArtworkError::Decode：{err:?}"
            );
        }

        // 恰好等于上限的宽/高仍能正常解码（限额是「不超过」，不是「小于」）。
        let edge_wide = rgba_png(image::RgbaImage::from_pixel(4096, 8, image::Rgba([200, 40, 40, 255])));
        let edge_tall = rgba_png(image::RgbaImage::from_pixel(8, 4096, image::Rgba([40, 200, 40, 255])));
        for png in [&edge_wide, &edge_tall] {
            let art = decode(png, 32).expect("4096 边界应可解码");
            assert_eq!((art.width, art.height), (32, 32));
            assert!(art.is_consistent());
        }
    }

    /// 限额 2/4：手工拼一个只有 PNG 签名 + IHDR（声称 100000×100000）+ 空 IDAT 的
    /// 「解压炸弹」。按声明尺寸解码需要约 40 GB，限额必须在读像素前就拒绝它。
    #[test]
    fn png_header_claiming_huge_dimensions_is_rejected_before_allocating() {
        fn crc32(bytes: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for &b in bytes {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if crc & 1 != 0 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        }
        fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            let mut crc_input = Vec::from(*kind);
            crc_input.extend_from_slice(data);
            out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
            out
        }
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&100_000u32.to_be_bytes());
        ihdr.extend_from_slice(&100_000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA，无压缩/过滤/隔行
        let mut png = Vec::new();
        png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
        png.extend_from_slice(&chunk(b"IHDR", &ihdr));
        png.extend_from_slice(&chunk(b"IDAT", &[0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]));
        png.extend_from_slice(&chunk(b"IEND", &[]));
        assert!(png.len() < 128, "夹具本身必须很小：{} 字节", png.len());

        let err = decode(&png, 72).expect_err("声称 100000×100000 的 PNG 应被限额拒绝");
        assert!(
            matches!(err, ArtworkError::Decode(_)),
            "应映射为 ArtworkError::Decode：{err:?}"
        );
    }

    /// 限额 3/4：损坏/截断/伪造签名的字节一律返回 Decode，不 panic。
    #[test]
    fn corrupt_png_bytes_are_decode_error() {
        let good = solid_png(64, 64, [10, 120, 220]);
        let truncated = &good[..good.len() / 2];
        let mut fake_sig = vec![137, 80, 78, 71, 13, 10, 26, 10];
        fake_sig.extend_from_slice(b"definitely not a png body");
        for (name, bytes) in [("截断", truncated), ("签名+垃圾", fake_sig.as_slice()), ("空", &[][..])] {
            let err = decode(bytes, 32).expect_err(&format!("{name} 应解码失败"));
            assert!(
                matches!(err, ArtworkError::Decode(_)),
                "{name} 应映射为 ArtworkError::Decode：{err:?}"
            );
        }
    }

    /// 限额 4/4：透明 PNG 正常解码，输出仍是 RGBA8，alpha 原样保留；
    /// 不得给透明像素铺 `#181818` 或任何不透明底色。
    #[test]
    fn transparent_png_keeps_rgba8_alpha_without_background_fill() {
        let mut img = image::RgbaImage::new(2, 2);
        img.put_pixel(0, 0, image::Rgba([255, 0, 0, 255])); // 不透明红
        img.put_pixel(1, 0, image::Rgba([0, 255, 0, 128])); // 半透明绿
        img.put_pixel(0, 1, image::Rgba([0, 0, 0, 0])); // 全透明
        img.put_pixel(1, 1, image::Rgba([0, 0, 255, 0])); // 全透明（带 RGB 残留）
        let png = rgba_png(img);
        // 目标尺寸等于源尺寸：resize_exact 直接拷贝，可逐像素比对。
        let art = decode(&png, 2).expect("透明 PNG 应能解码");
        assert_eq!((art.width, art.height), (2, 2));
        assert_eq!(art.rgba.len(), 2 * 2 * 4);
        assert!(art.is_consistent());
        assert_eq!(&art.rgba[0..4], &[255, 0, 0, 255], "不透明红应原样保留");
        assert_eq!(&art.rgba[4..8], &[0, 255, 0, 128], "半透明像素的 alpha 应原样保留");
        assert_eq!(&art.rgba[8..12], &[0, 0, 0, 0], "全透明像素不得被铺底");
        assert_eq!(art.rgba[15], 0, "alpha=0 必须保留");
        assert_ne!(&art.rgba[12..16], &[0x18, 0x18, 0x18, 255], "不得铺 #181818 不透明底");

        // 放大路径：4×4 透明边框 + 2×2 不透明中心，放大到 8×8 后四角仍透明、中心不透明。
        let mut framed = image::RgbaImage::from_pixel(4, 4, image::Rgba([0, 0, 0, 0]));
        for y in 1..3 {
            for x in 1..3 {
                framed.put_pixel(x, y, image::Rgba([255, 128, 0, 255]));
            }
        }
        let art = decode(&rgba_png(framed), 8).expect("带透明边框的 PNG 应能解码");
        let alpha_at = |x: u32, y: u32| art.rgba[((y * 8 + x) * 4 + 3) as usize];
        for (x, y) in [(0u32, 0u32), (7, 0), (0, 7), (7, 7)] {
            assert_eq!(alpha_at(x, y), 0, "角点 ({x},{y}) 应保持透明");
        }
        assert_eq!(alpha_at(4, 4), 255, "中心应保持不透明");
    }

    /// 限额 5/4：小图/非正方形图仍按原逻辑「居中裁方 + Triangle 缩放」，不被限额误伤。
    #[test]
    fn tiny_non_square_png_is_still_center_cropped_and_scaled() {
        // 5×3：左 2 列红、右 3 列蓝；居中裁方取 x∈[1,4)（1 列红 + 2 列蓝），再放大到 16×16。
        let img = image::RgbImage::from_fn(5, 3, |x, _| {
            if x < 2 {
                image::Rgb([255, 0, 0])
            } else {
                image::Rgb([0, 0, 255])
            }
        });
        let mut png = Vec::new();
        {
            let dynimg = DynamicImage::ImageRgb8(img);
            let mut cursor = std::io::Cursor::new(&mut png);
            dynimg.write_to(&mut cursor, image::ImageFormat::Png).unwrap();
        }
        let art = decode(&png, 16).expect("小图应能解码并放大");
        assert_eq!((art.width, art.height), (16, 16));
        assert_eq!(art.rgba.len(), 16 * 16 * 4);
        assert!(art.is_consistent());
        let px = |x: u32, y: u32| -> [u8; 4] {
            let at = ((y * 16 + x) * 4) as usize;
            [art.rgba[at], art.rgba[at + 1], art.rgba[at + 2], art.rgba[at + 3]]
        };
        let left = px(1, 8);
        let right = px(14, 8);
        assert!(left[0] > 200 && left[2] < 60, "裁方后左侧应偏红：{left:?}");
        assert!(right[2] > 200 && right[0] < 60, "裁方后右侧应偏蓝：{right:?}");
        assert_eq!(px(0, 0)[3], 255, "不透明 RGB 源图输出 alpha 应为 255");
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

    /// AC-1.4：占位符必须画出非透明图形，同时背景保持透明（无底色方块）。
    #[test]
    fn ac_1_4_placeholder_is_not_blank() {
        for glyph in [
            PlaceholderGlyph::SleepCat,
            PlaceholderGlyph::CatHead,
            PlaceholderGlyph::Headphones,
        ] {
            for dark in [true, false] {
                let p = placeholder_with_glyph(72, dark, glyph);
                assert_eq!((p.width, p.height), (72, 72));
                assert!(p.is_consistent());
                let non_transparent = p.rgba.chunks(4).filter(|c| c[3] > 0).count();
                let transparent = p.rgba.chunks(4).filter(|c| c[3] == 0).count();
                assert!(
                    non_transparent > 150,
                    "{glyph:?} dark={dark} 图形像素太少：{non_transparent}"
                );
                assert!(transparent > 500, "{glyph:?} dark={dark} 背景未透明：{transparent}");
                // 四角必须在图形之外（完全透明）
                for (x, y) in [(0u32, 0u32), (71, 0), (0, 71), (71, 71)] {
                    let at = ((y * 72 + x) * 4) as usize;
                    assert_eq!(p.rgba[at + 3], 0, "{glyph:?} 角点 ({x},{y}) 不透明");
                }
                // 预乘不变量：r,g,b 均不超过 a
                for c in p.rgba.chunks(4) {
                    assert!(
                        c[0] <= c[3] && c[1] <= c[3] && c[2] <= c[3],
                        "{glyph:?} 违反预乘约束：{c:?}"
                    );
                }
            }
        }
    }

    /// 深浅两套配色：深色任务栏的图形明显亮于浅色任务栏，且两套 key 应区分。
    #[test]
    fn placeholder_dark_mode_draws_light_glyph() {
        for glyph in [
            PlaceholderGlyph::SleepCat,
            PlaceholderGlyph::CatHead,
            PlaceholderGlyph::Headphones,
        ] {
            let d = placeholder_with_glyph(72, true, glyph);
            let l = placeholder_with_glyph(72, false, glyph);
            let mut checked = 0;
            for (dc, lc) in d.rgba.chunks(4).zip(l.rgba.chunks(4)) {
                if dc[3] > 200 && lc[3] > 200 {
                    assert!(dc[0] > 180, "深色模式图形应为浅色：{dc:?}");
                    assert!(lc[0] < 90, "浅色模式图形应为深色：{lc:?}");
                    checked += 1;
                }
            }
            assert!(checked > 50, "{glyph:?} 实心像素不足，无法验证配色");
        }
    }

    #[test]
    fn placeholder_size_one_does_not_panic() {
        for glyph in [
            PlaceholderGlyph::SleepCat,
            PlaceholderGlyph::CatHead,
            PlaceholderGlyph::Headphones,
        ] {
            for size in [1u32, 2, 3, 7, 16] {
                for dark in [true, false] {
                    let p = placeholder_with_glyph(size, dark, glyph);
                    assert_eq!(p.rgba.len(), (size * size * 4) as usize);
                }
            }
        }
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
