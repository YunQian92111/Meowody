// SPDX-License-Identifier: GPL-3.0-only
//! 竖排（±90°）文字必须真的画得出来 —— 端到端像素验证。
//!
//! # 为什么这条测试必须存在
//!
//! 竖排文字走的是「横排到中间纹理 → 旋转贴回主目标」两段式链路，中间任何一环
//! 出错都表现为**画面全空**，而单元测试（`unrotate_rect` / `rotated_bounds`）
//! 只验证数学、验证不到「缓存键与排版矩形是否配套」这类顺序错误。
//!
//! 实证：`TextLayer::prepare` 曾在**建缓存键之后**才把矩形换成换轴坐标系，
//! 于是「按 48 宽写入缓存、按 336 宽查询」，缓存永远查不到 ⇒ `areas` 恒空
//! ⇒ 竖排一个字都画不出来。当时 360×48 横排 `bright=649`、48×360 竖排
//! `bright=0`，两个纯函数单测却全绿。这条测试用真实 GPU 渲染拦住这个回归。
//!
//! 需要可用 GPU（AC-NF2.4 的前提）；没有设备时应当**失败**而不是跳过，
//! 否则等于把缺陷藏起来。

use meowody_core::Rect;
use meowody_render::{GpuContext, Overflow, Rgba8, Scene, TextItem};

fn bright_pixels(frame: &meowody_render::Frame, w: u32, h: u32) -> usize {
    let mut bright = 0;
    for y in 0..h as usize {
        for x in 0..w as usize {
            let o = y * frame.stride as usize + x * 4;
            let (b, g, r, a) = (
                frame.pixels[o],
                frame.pixels[o + 1],
                frame.pixels[o + 2],
                frame.pixels[o + 3],
            );
            if a > 0 && r > 60 && (r as u32 + g as u32 + b as u32) > 240 {
                bright += 1;
            }
        }
    }
    bright
}

fn render_vertical(rotation: i32, out: &str) {
    // 48 宽 × 360 高：与左侧任务栏一致（AC-6.2 的 Cw90）
    let (w, h) = (48u32, 360u32);
    let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");
    let mut scene = Scene::new(w, h).with_rotation(rotation);
    scene.push_rect(0, 0, w as i32, h as i32, Rgba8::rgba(32, 32, 32, 255));
    let half = (h / 2) as i32;
    scene.push_text(TextItem::new(
        "作词 : 胡如虹",
        18.0,
        22.5,
        Rgba8::rgba(255, 255, 255, 255),
        Rect::from_xywh(0, 12, w as i32, half - 12),
    ));
    scene.push_text(
        TextItem::new(
            "今天我 寒夜里看雪飘过",
            15.0,
            18.75,
            Rgba8::rgba(170, 170, 170, 255),
            Rect::from_xywh(0, half + 4, w as i32, half - 16),
        )
        .with_overflow(Overflow::Ellipsis),
    );
    let frame = gpu.render(&scene).expect("渲染失败");
    let bright = bright_pixels(&frame, w, h);
    assert!(
        bright > 200,
        "{} 下没有任何文字像素（bright={bright}）：竖排链路断了",
        out
    );
}

/// 左侧任务栏：顺时针 90°。
#[test]
fn vertical_left_taskbar_renders_text() {
    render_vertical(90, "Cw90 48x360");
}

/// 右侧任务栏：逆时针 90°。
#[test]
fn vertical_right_taskbar_renders_text() {
    render_vertical(-90, "Ccw90 48x360");
}

/// 横排同样要能画（对照组：证明失败确实来自旋转链路而不是字体）。
#[test]
fn horizontal_renders_text() {
    let (w, h) = (360u32, 48u32);
    let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");
    let mut scene = Scene::new(w, h);
    scene.push_rect(0, 0, w as i32, h as i32, Rgba8::rgba(32, 32, 32, 255));
    scene.push_text(TextItem::new(
        "作词 : 胡如虹",
        18.0,
        22.5,
        Rgba8::rgba(255, 255, 255, 255),
        Rect::from_xywh(0, 0, w as i32, h as i32),
    ));
    let frame = gpu.render(&scene).expect("渲染失败");
    let bright = bright_pixels(&frame, w, h);
    assert!(bright > 200, "横排也没有文字像素（bright={bright}）");
}

/// 旋转**方向**必须符合需求 §5.3：左侧顺时针、右侧逆时针。
///
/// # 为什么必须和「真值」比，而不是和另一个分支比
///
/// 这条链路的两个分支（`dir>0` / `dir<0`）曾**互相写反**：`+90` 实际输出逆时针、
/// `-90` 实际输出顺时针。当时所有单元测试全绿，因为：
/// - `unrotate_rect` 的角点断言只验证「宽高互换 + 某个偏移」，两个分支各自看都自洽；
/// - 两个分支互相比更不行 —— 它们只是把彼此的错误对调。
///
/// 只有「横排基准图 + 独立按定义算出的真值旋转」逐像素比对才能定位。
/// 实证：修复前 `+90 vs 真值顺时针` 差异 1750/17280（10.1%），
/// 修复后 **0/17280**；`-90 vs 真值逆时针` 同样 **0/17280**。
#[test]
fn rotation_direction_matches_spec() {
    // 中间纹理（横排）360×48：一行文字，矩形取满宽度，位置与目标矩形严格对应。
    let (mw, mh) = (360u32, 48u32);
    let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");

    // 目标矩形：屏幕朝向 48×360 里的 (0, 12, 48, 336)。
    // 顺时针 ⇒ 中间纹理 (12, 0, 336, 48)；逆时针 ⇒ 中间纹理 (0, 0, 348, 48)。
    // 两者数学上都对，所以基准图按各自的矩形分别渲染。
    let cases: [(&str, i32, i32); 2] = [("顺时针（Left）", 90, 12), ("逆时针（Right）", -90, 0)];
    for (name, deg, mid_x) in cases {
        let mid_w = if deg > 0 { 336 } else { 348 };

        // 基准：中间纹理上的横排渲染
        let mut mid_scene = Scene::new(mw, mh);
        mid_scene.push_rect(0, 0, mw as i32, mh as i32, Rgba8::rgba(32, 32, 32, 255));
        mid_scene.push_text(TextItem::new(
            "作词 : 胡如虹",
            18.0,
            22.5,
            Rgba8::rgba(255, 255, 255, 255),
            Rect::from_xywh(mid_x, 0, mid_w, mh as i32),
        ));
        let mid = gpu.render(&mid_scene).expect("中间纹理渲染失败");

        // 实际：竖排渲染（内部会走「横排 → 旋转贴回」）
        let (w, h) = (48u32, 360u32);
        let mut scene = Scene::new(w, h).with_rotation(deg);
        scene.push_rect(0, 0, w as i32, h as i32, Rgba8::rgba(32, 32, 32, 255));
        scene.push_text(TextItem::new(
            "作词 : 胡如虹",
            18.0,
            22.5,
            Rgba8::rgba(255, 255, 255, 255),
            Rect::from_xywh(0, 12, w as i32, h as i32 - 12),
        ));
        let got = gpu.render(&scene).expect("竖排渲染失败");

        // 真值旋转：直接按定义算 —— 顺时针把源左上角送到目标右上角，
        // 逆时针把它送到目标左下角。**独立于被测实现**。
        let mut expected = vec![0u8; (w * h * 4) as usize];
        for dy in 0..h as usize {
            for dx in 0..w as usize {
                // 目标像素 (dx,dy) 对应的源像素
                let (sx, sy) = if deg > 0 {
                    (dy, mh as usize - 1 - dx)
                } else {
                    (mw as usize - 1 - dy, dx)
                };
                let so = sy * mid.stride as usize + sx * 4;
                let do_ = dy * (w as usize) * 4 + dx * 4;
                expected[do_..do_ + 4].copy_from_slice(&mid.pixels[so..so + 4]);
            }
        }

        // 逐像素比对（容差 24：两条路径的采样相位在同一格内，不应有差异）
        let mut bad = 0usize;
        for y in 0..h as usize {
            for x in 0..w as usize {
                let o = y * got.stride as usize + x * 4;
                let e = y * (w as usize) * 4 + x * 4;
                let d = (0..3)
                    .map(|k| (got.pixels[o + k] as i32 - expected[e + k] as i32).abs())
                    .max()
                    .unwrap_or(0);
                if d > 24 {
                    bad += 1;
                }
            }
        }
        let total = (w * h) as usize;
        assert!(
            bad == 0,
            "{name} 旋转方向与真值不符：{bad}/{total} 像素差异（旋转反了）"
        );
    }
}

/// 文字项清空后，上一帧的字形**必须消失**。
///
/// # 为什么这条测试必须存在
///
/// `TextLayer::prepare` 第一版在「没有任何文字项」时直接 `return Ok(())`。
/// 而 glyphon 的 `Renderer::prepare` 是在**它自己内部**开头 `glyph_vertices.clear()`
/// 的 —— 提前返回就绕过了这次清空，上一帧准备好的字形顶点还留在 renderer 里，
/// 紧接着的 `render()` 会把它们**原样再画一遍**。
///
/// 真机表现（2026-12-05 22:24 实测）：设置里关掉「显示歌词」后
/// `lyrics_bundle` 确实清空了（诊断报「歌词：有结果=false，行数=0」），
/// 屏幕上的歌词却一动不动，看起来像开关是假的。
///
/// 这条测试用同一个 `GpuContext` 连续渲染两帧：第一帧有字，第二帧没字，
/// 断言第二帧的亮像素数接近 0。去掉 `prepare` 末尾那次空 `prepare` 调用
/// （即恢复「keys 空就 return」）会让它 FAIL。
#[test]
fn clearing_text_items_removes_previous_glyphs() {
    let (w, h) = (360u32, 48u32);
    let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");

    let mut with_text = Scene::new(w, h);
    with_text.push_rect(0, 0, w as i32, h as i32, Rgba8::rgba(32, 32, 32, 255));
    with_text.push_text(TextItem::new(
        "关掉歌词之后这行字必须消失",
        18.0,
        22.5,
        Rgba8::rgba(255, 255, 255, 255),
        Rect::from_xywh(0, 0, w as i32, h as i32),
    ));
    let first = gpu.render(&with_text).expect("渲染失败");
    let bright_first = bright_pixels(&first, w, h);
    assert!(
        bright_first > 200,
        "第一帧就该有字（bright={bright_first}）—— 前提不成立，后面的断言没有意义"
    );

    // 第二帧：只有背景，没有任何文字项。
    let mut without_text = Scene::new(w, h);
    without_text.push_rect(0, 0, w as i32, h as i32, Rgba8::rgba(32, 32, 32, 255));
    let second = gpu.render(&without_text).expect("渲染失败");
    let bright_second = bright_pixels(&second, w, h);
    assert!(
        bright_second == 0,
        "文字项已清空，上一帧的字形却还在（bright={bright_second}，第一帧 {bright_first}）：\
         要么 `prepare` 在空输入时提前返回，要么 `render` 没被调用"
    );
}
