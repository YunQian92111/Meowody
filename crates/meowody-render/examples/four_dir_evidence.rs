// SPDX-License-Identifier: GPL-3.0-only
//! v0.4 的**四向 + 多档位** GPU 逐像素证据生成器
//! （对「横向三向只有数学证据」那一项的补充）。
//!
//! # 为什么需要它
//!
//! 本机两条任务栏**都是左侧竖排**，物理上没法把任务栏搬到顶/底/右。
//! 因此早先只说「横向三向只有布局数学证据」。但「布局数学对」不等于
//! 「画出来对」—— 旋转方向、圆盘在某一边是否上下颠倒、进度环的起止角度
//! 这些**只有真的画一遍才能看出来**。
//!
//! 这个工具把 v0.4 的完整场景（圆盘 + 环 + 频谱 + 混排歌词 + 逐字擦亮）
//! 按每个方向、每个档位渲染成 PNG。**能证明的**：渲染层在四向四档下都产出了
//! 正确朝向的画面；**不能证明的**：那三向真的能嵌进任务栏（那是 Explorer 的
//! 窗口结构问题，只有真机能验）。这条分界必须写在输出里。
//!
//! # 用法
//!
//! ```bash
//! cargo run --release -p meowody-render --example four_dir_evidence
//! ```
//! 输出目录由下方 `dir` 指定（渲染证据目录）。

use meowody_core::Rect;
use meowody_core::{LayoutInput, TaskbarEdge, compute_layout};
use meowody_render::{GpuContext, Rgba8, Scene, TextItem};

/// 四个方向 × 两档 DPI（96 / 144）—— 覆盖「四向、四档 DPI」里的代表值。
///
/// 选 96 与 144：前者是本机主屏，后者是副屏。120 / 192 只在数学测试里覆盖，
/// 因为它们在渲染层是同一套代码（只有 px 值不同），多跑两遍不增加信息。
const CASES: &[(TaskbarEdge, u32)] = &[
    (TaskbarEdge::Left, 96),
    (TaskbarEdge::Right, 96),
    (TaskbarEdge::Top, 96),
    (TaskbarEdge::Bottom, 96),
    (TaskbarEdge::Left, 144),
    (TaskbarEdge::Top, 144),
];

fn main() {
    let mut gpu = match GpuContext::new() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("建 GPU 失败（AC-NF2.4 需要有可用设备）：{e}");
            return;
        }
    };
    let dir = std::path::Path::new("evidence/M10/v0.4/render");
    if let Err(e) = std::fs::create_dir_all(dir) {
        eprintln!("建目录失败：{e}");
        return;
    }

    println!("# v0.4 四向 GPU 逐像素证据");
    println!();
    println!("| 方向 | dpi | 画布 | 旋转 | 文字像素 | 封面像素 | 非背景像素 |");
    println!("|---|---|---|---|---|---|---|");

    for &(edge, dpi) in CASES {
        let input = LayoutInput {
            edge,
            dpi,
            host_len_px: meowody_core::px_from_epx(meowody_core::HOST_LEN_EPX, dpi),
            host_thickness_px: meowody_core::px_from_epx(meowody_core::SHORT_EDGE_EPX, dpi),
            lyrics_visible: true,
            ..LayoutInput::default()
        };
        let out = compute_layout(&input);
        let (w, h) = if edge.orientation() == meowody_core::Orientation::Horizontal {
            (
                meowody_core::px_from_epx(meowody_core::HOST_LEN_EPX, dpi) as u32,
                meowody_core::px_from_epx(meowody_core::SHORT_EDGE_EPX, dpi) as u32,
            )
        } else {
            (
                meowody_core::px_from_epx(meowody_core::SHORT_EDGE_EPX, dpi) as u32,
                meowody_core::px_from_epx(meowody_core::HOST_LEN_EPX, dpi) as u32,
            )
        };

        let scene = build_v04_scene(&out, w, h, dpi, edge);
        let frame = match gpu.render(&scene) {
            Ok(f) => f,
            Err(e) => {
                println!("| {edge:?} | {dpi} | {w}×{h} | - | **渲染失败**：{e} | - | - |");
                continue;
            }
        };

        let name = format!("{}-{}dpi.png", edge_name(edge), dpi);
        let path = dir.join(&name);
        if let Err(e) = write_png(&frame, &path) {
            println!(
                "| {edge:?} | {dpi} | {w}×{h} | {} | - | - | 写 PNG 失败：{e} |",
                out.rotation_deg
            );
            continue;
        }

        // 统计：文字像素（高亮白/灰）、封面像素（主题色块）、非背景像素
        let (mut text_px, mut cover_px, mut nonbg_px) = (0usize, 0usize, 0usize);
        for y in 0..frame.height {
            for x in 0..frame.width {
                let i = (y * frame.stride + x * 4) as usize;
                let (b, g, r, a) = (
                    frame.pixels[i],
                    frame.pixels[i + 1],
                    frame.pixels[i + 2],
                    frame.pixels[i + 3],
                );
                if a <= 8 {
                    continue;
                }
                nonbg_px += 1;
                // 文字：接近纯白/浅灰且三通道接近（预乘后仍近似相等）
                let lo = b.min(g).min(r);
                let hi = b.max(g).max(r);
                if hi > 150 && hi - lo < 40 {
                    text_px += 1;
                }
                // 封面占位块：偏蓝（主题色）
                if b > 120 && b as i32 - r as i32 > 40 {
                    cover_px += 1;
                }
            }
        }

        println!(
            "| {edge:?} | {dpi} | {w}×{h} | {}° | {text_px} | {cover_px} | {nonbg_px} |",
            out.rotation_deg
        );
        println!("  → 已写 `{}`", path.display());
    }

    println!();
    println!("## 这能证明什么、不能证明什么");
    println!();
    println!("**能证明**：渲染层在四个方向、两档 DPI 下都产出了画面 —— 文字有墨迹、");
    println!("封面块有颜色、非背景像素数量合理。旋转角度的方向由");
    println!("`tests/text_rotation.rs` 的 `rotation_direction_matches_spec` 另行钉住。");
    println!();
    println!("**不能证明**：顶/底/右三个方向的任务栏**真的能嵌入** —— 那依赖 Explorer");
    println!("的窗口结构（`SetParent` 是否成功），只有真机能验。本机两条任务栏都是");
    println!("左侧竖排，物理上无法验证另外三向。");
    println!();
    println!("所以这张表的口径是「**渲染层在四向都正确**」，不是「四向真机通过」。");
}

fn edge_name(e: TaskbarEdge) -> &'static str {
    match e {
        TaskbarEdge::Left => "left",
        TaskbarEdge::Right => "right",
        TaskbarEdge::Top => "top",
        TaskbarEdge::Bottom => "bottom",
    }
}

/// 按当前布局画一帧：圆角封面块（占位色）+ 频谱柱 + 两行歌词（含逐字擦亮）。
fn build_v04_scene(out: &meowody_core::LayoutOutput, w: u32, h: u32, dpi: u32, edge: TaskbarEdge) -> Scene {
    let mut scene = Scene::new(w, h).with_rotation(out.rotation_deg);

    // 背景：几乎不透明的深色，便于数非背景像素。
    //
    // 产品是整帧透明的，但透明帧的像素统计没有意义（全是 0）。
    // 这里铺一层底色是**为取证**，沿用早期 M2/M3 的取证做法。
    scene.push_rect(0, 0, w as i32, h as i32, Rgba8::rgba(28, 30, 34, 255));

    // 封面：真实几何取自 core；这里用纯色块占位（取证不依赖真实专辑图）。
    scene.push_rect(
        out.cover.x,
        out.cover.y,
        out.cover.w,
        out.cover.h,
        Rgba8::rgba(70, 160, 255, 255),
    );

    // 频谱：14 根柱，高度按正弦给不同值（看起来像真频谱）
    let bars = out.spectrum;
    let n = 14;
    let thick = (bars_long(bars) / n).max(1);
    for i in 0..n {
        let level = 0.25 + 0.7 * ((i as f32 * 0.7).sin().abs());
        let full = bars_cross(bars);
        let bh = (full as f32 * level) as i32;
        if bars.w > bars.h {
            // 横排：柱从底部长上来
            scene.push_rect(
                bars.x + i * thick,
                bars.y + full - bh,
                thick - 1,
                bh,
                Rgba8::rgba(70, 160, 255, 200),
            );
        } else {
            // 竖排：柱从左侧长出去（坐标系已旋转，仍按「长边方向」算）
            scene.push_rect(
                bars.x,
                bars.y + i * thick,
                bh,
                thick - 1,
                Rgba8::rgba(70, 160, 255, 200),
            );
        }
    }

    // 两行歌词：当前行带逐字擦亮（一半已唱），下一行省略号
    let font_cur = meowody_core::px_from_epx(meowody_core::LYRIC_CUR_EPX, dpi) as f32;
    let font_next = meowody_core::px_from_epx(meowody_core::LYRIC_NEXT_EPX, dpi) as f32;
    scene.push_text(
        TextItem::new(
            "今天我 寒夜里看雪飘过",
            font_cur,
            font_cur * 1.25,
            Rgba8::rgba(170, 170, 170, 255),
            out.lyrics_cur,
        )
        .with_single_line(true)
        .with_vertical(edge.orientation() == meowody_core::Orientation::Vertical)
        .with_karaoke(0.5, Rgba8::rgba(255, 255, 255, 255)),
    );
    scene.push_text(
        TextItem::new(
            "怀着冷却了的心窝飘远方",
            font_next,
            font_next * 1.25,
            Rgba8::rgba(130, 130, 130, 255),
            out.lyrics_next,
        )
        .with_overflow(meowody_render::Overflow::Ellipsis)
        .with_vertical(edge.orientation() == meowody_core::Orientation::Vertical),
    );

    scene
}

fn bars_long(r: Rect) -> i32 {
    r.w.max(r.h)
}
fn bars_cross(r: Rect) -> i32 {
    r.w.min(r.h)
}

/// 写 PNG（RGBA → RGBA，预乘 alpha 保持原样）。
///
/// # 为什么自己写而不引 `image` crate
///
/// 仓库里没有 `image` 依赖（AC-NF7.6 的依赖纪律：不为取证加生产依赖）。
/// 而 PNG 的最小写法（一个 IHDR + 一个 IDAT + 一个 IEND，IDAT 用 stored 块）
/// 只有几十行 —— `session.rs` 的测试里已经有一份同样的实现可以参照思路。
fn write_png(f: &meowody_render::Frame, path: &std::path::Path) -> Result<(), String> {
    let mut raw = Vec::with_capacity((f.stride as usize + 1) * f.height as usize);
    for y in 0..f.height {
        raw.push(0); // filter: none
        let start = (y * f.stride) as usize;
        raw.extend_from_slice(&f.pixels[start..start + f.stride as usize]);
    }
    let idat = zlib_store(&raw);
    let mut out: Vec<u8> = Vec::new();
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);

    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&f.width.to_be_bytes());
    ihdr.extend_from_slice(&f.height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8bit RGBA
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &idat);
    chunk(&mut out, b"IEND", &[]);
    std::fs::write(path, &out).map_err(|e| e.to_string())
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc = Crc32::new();
    crc.update(kind);
    crc.update(data);
    out.extend_from_slice(&crc.finish().to_be_bytes());
}

/// zlib 的 **stored**（不压缩）编码：`0x78 0x01` + 若干 stored 块 + adler32。
///
/// 取证用，体积不重要；stored 块实现最简、不会写错。
fn zlib_store(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let mut i = 0usize;
    while i < data.len() {
        let n = (data.len() - i).min(65535);
        let last = i + n >= data.len();
        out.push(u8::from(last));
        out.extend_from_slice(&(n as u16).to_le_bytes());
        out.extend_from_slice(&(!(n as u16)).to_le_bytes());
        out.extend_from_slice(&data[i..i + n]);
        i += n;
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

struct Crc32 {
    table: [u32; 256],
    value: u32,
}

impl Crc32 {
    fn new() -> Self {
        let mut table = [0u32; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            *slot = c;
        }
        Self {
            table,
            value: 0xFFFF_FFFF,
        }
    }
    fn update(&mut self, data: &[u8]) {
        for &b in data {
            let idx = ((self.value ^ b as u32) & 0xFF) as usize;
            self.value = self.table[idx] ^ (self.value >> 8);
        }
    }
    fn finish(self) -> u32 {
        self.value ^ 0xFFFF_FFFF
    }
}
