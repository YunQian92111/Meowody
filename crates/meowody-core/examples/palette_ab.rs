// SPDX-License-Identifier: GPL-3.0-only
//! v2.1 B4 实验 E2（U9）A/B 对照图生成器（证据工具，不参与产品运行路径）。
//!
//! 用产品真实函数 `CoverPalette::lerp`（A，默认 sRGB 线性）与
//! `CoverPalette::lerp_oklab`（B，env 开关实验）渲染青瓷↔暖橙 160ms 换色 17 帧色带，
//! 输出两张 PNG（A-srgb.png / B-oklab.png）与原始数值 `values.csv`，供用户目视裁决。
//!
//! 用法：`cargo run -p meowody-core --example palette_ab -- <输出目录>`

use std::fmt::Write as _;
use std::path::PathBuf;

use meowody_core::cover_palette::CoverPalette;
use meowody_core::preview::encode_png_rgba;

fn main() {
    let dir = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let _ = std::fs::create_dir_all(&dir);
    let a = CoverPalette {
        main: [92, 224, 212],
        accent: [240, 140, 60],
        from_cover: true,
    };
    let b = CoverPalette {
        main: [240, 140, 60],
        accent: [92, 224, 212],
        from_cover: false,
    };
    const TILES: usize = 17;
    const TILE_W: usize = 40;
    const TILE_H: usize = 80;
    let w = (TILES * TILE_W) as u32;
    let h = TILE_H as u32;
    let mut img_a = Vec::with_capacity((w * h * 4) as usize);
    let mut img_b = Vec::with_capacity((w * h * 4) as usize);
    let mut csv = String::from("t,srgb_main_r,srgb_main_g,srgb_main_b,oklab_main_r,oklab_main_g,oklab_main_b\n");
    for i in 0..TILES {
        let t = i as f32 / (TILES - 1) as f32;
        let ca = CoverPalette::lerp(&a, &b, t);
        let cb = CoverPalette::lerp_oklab(&a, &b, t);
        let _ = writeln!(
            csv,
            "{t:.4},{},{},{},{},{},{}",
            ca.main[0], ca.main[1], ca.main[2], cb.main[0], cb.main[1], cb.main[2]
        );
        for _y in 0..TILE_H {
            for _x in 0..TILE_W {
                img_a.extend_from_slice(&[ca.main[0], ca.main[1], ca.main[2], 255]);
                img_b.extend_from_slice(&[cb.main[0], cb.main[1], cb.main[2], 255]);
            }
        }
    }
    std::fs::write(dir.join("A-srgb.png"), encode_png_rgba(w, h, &img_a)).expect("write A");
    std::fs::write(dir.join("B-oklab.png"), encode_png_rgba(w, h, &img_b)).expect("write B");
    std::fs::write(dir.join("values.csv"), csv).expect("write csv");
    let mid_a = CoverPalette::lerp(&a, &b, 0.5).main;
    let mid_b = CoverPalette::lerp_oklab(&a, &b, 0.5).main;
    println!("midpoint A(sRGB)={mid_a:?} B(OKLab)={mid_b:?}");
}
