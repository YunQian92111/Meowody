// SPDX-License-Identifier: GPL-3.0-only
//! 占位图真实渲染预览（证据工具，不参与产品运行路径）。
//!
//! 调用产品真实函数 `placeholder_with_glyph`，输出三种造型在深色 / 浅色模拟任务栏上的
//! 合成图，以及转换回直通 alpha 的透明 PNG 原图，供目视验收。
//!
//! 用法：`cargo run -p meowody-media --example placeholder_preview -- <输出目录>`

use std::path::PathBuf;

use meowody_media::Artwork;
use meowody_media::artwork::{PlaceholderGlyph, placeholder_with_glyph};

struct Canvas {
    buf: Vec<u8>,
    w: u32,
    h: u32,
}

impl Canvas {
    fn new(w: u32, h: u32, bg: [u8; 3]) -> Self {
        let mut c = Self {
            buf: vec![0u8; (w * h * 4) as usize],
            w,
            h,
        };
        c.fill_rect((0, 0, w, h), bg);
        c
    }

    fn fill_rect(&mut self, (x, y, w, h): (u32, u32, u32, u32), rgb: [u8; 3]) {
        for yy in y..(y + h).min(self.h) {
            for xx in x..(x + w).min(self.w) {
                let at = ((yy * self.w + xx) * 4) as usize;
                self.buf[at] = rgb[0];
                self.buf[at + 1] = rgb[1];
                self.buf[at + 2] = rgb[2];
                self.buf[at + 3] = 255;
            }
        }
    }

    /// 把预乘 RGBA 贴图合成到非预乘画布上。
    fn blit_premul(&mut self, art: &Artwork, dst_x: u32, dst_y: u32) {
        for y in 0..art.height {
            let sy = y + dst_y;
            if sy >= self.h {
                continue;
            }
            for x in 0..art.width {
                let sx = x + dst_x;
                if sx >= self.w {
                    continue;
                }
                let src = ((y * art.width + x) * 4) as usize;
                let dst = ((sy * self.w + sx) * 4) as usize;
                let a = art.rgba[src + 3] as u32;
                let inv = 255 - a;
                for (s_byte, d_byte) in art.rgba[src..src + 3].iter().zip(self.buf[dst..dst + 3].iter_mut()) {
                    let v = *s_byte as u32 + (*d_byte as u32 * inv + 127) / 255;
                    *d_byte = v.min(255) as u8;
                }
                self.buf[dst + 3] = 255;
            }
        }
    }

    fn save(&self, path: &std::path::Path) {
        image::save_buffer_with_format(
            path,
            &self.buf,
            self.w,
            self.h,
            image::ColorType::Rgba8,
            image::ImageFormat::Png,
        )
        .unwrap_or_else(|e| panic!("写 PNG 失败 {}: {e}", path.display()));
    }
}

fn save_raw_straight(path: &std::path::Path, art: &Artwork) {
    let mut straight = art.rgba.clone();
    for px in straight.chunks_mut(4) {
        let a = px[3] as u32;
        for v in px.iter_mut().take(3) {
            let val = (*v as u32 * 255 + a / 2).checked_div(a).unwrap_or(0).min(255) as u8;
            *v = if a > 0 { val } else { 0 };
        }
    }
    image::save_buffer_with_format(
        path,
        &straight,
        art.width,
        art.height,
        image::ColorType::Rgba8,
        image::ImageFormat::Png,
    )
    .unwrap_or_else(|e| panic!("写 PNG 失败 {}: {e}", path.display()));
}

fn main() {
    let dir = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&dir).expect("创建输出目录");

    let glyphs = [
        ("P1_sleepcat", PlaceholderGlyph::SleepCat),
        ("P3_cathead", PlaceholderGlyph::CatHead),
        ("Q2_headphones", PlaceholderGlyph::Headphones),
    ];
    let sizes = [72u32, 56, 48, 40];
    let dark_bg = [32u8, 34, 42];
    let light_bg = [243u8, 244, 248];

    for (name, glyph) in glyphs {
        for dark in [true, false] {
            let tag = if dark { "dark" } else { "light" };
            let raw72 = placeholder_with_glyph(72, dark, glyph);
            save_raw_straight(&dir.join(format!("{name}_raw_{tag}.png")), &raw72);

            let (cw, ch) = (680u32, 210u32);
            let mut canvas = Canvas::new(cw, ch, [18, 19, 23]);

            let rows = [
                (if dark { dark_bg } else { light_bg }, true),
                (if dark { light_bg } else { dark_bg }, false),
            ];
            for (row, (bg, is_right_theme)) in rows.into_iter().enumerate() {
                let by = 10 + row as u32 * 100;
                canvas.fill_rect((0, by, cw, 88), bg);
                let mut x = 16u32;
                for &s in &sizes {
                    let a = placeholder_with_glyph(s, dark, glyph);
                    let y_off = (88 - s) / 2;
                    canvas.blit_premul(&a, x, by + y_off);
                    x += s + 36;
                }
                let bar_x = x + 12;
                let bar_bg = match (is_right_theme, dark) {
                    (true, true) => [40, 43, 52],
                    (true, false) => [255, 255, 255],
                    (false, true) => [250, 250, 252],
                    (false, false) => [26, 28, 34],
                };
                let t1 = if bar_bg[0] < 128 { [225, 229, 237] } else { [40, 44, 52] };
                let t2 = if bar_bg[0] < 128 {
                    [130, 136, 150]
                } else {
                    [125, 131, 142]
                };
                canvas.fill_rect((bar_x, by + 14, 260, 60), bar_bg);
                let icon40 = placeholder_with_glyph(40, dark, glyph);
                canvas.blit_premul(&icon40, bar_x + 10, by + 24);
                canvas.fill_rect((bar_x + 60, by + 30, 168, 10), t1);
                canvas.fill_rect((bar_x + 60, by + 46, 110, 8), t2);
            }

            canvas.save(&dir.join(format!("{name}_{tag}_bars.png")));
        }
    }
    println!("placeholder previews written to {}", dir.display());
}
