// SPDX-License-Identifier: GPL-3.0-only
//! v0.4 逐字擦亮（§3.6.5）的**像素级**验收。
//!
//! # 这条测试守的是一整条链路
//!
//! `网易云 YRC` → `parse_yrc` 出逐字段 → `merge_words` 挂到 LRC 行上 →
//! `Lyrics::word_progress` 算出字数比例 → `TextItem::with_karaoke` →
//! `layout_one` 用 `set_rich_text` 切成两个 span → glyphon 按
//! `glyph.color` 上色 → 屏幕上「唱过的字是亮色、没唱的暗色」。
//!
//! 中间任何一环断掉，界面上都只是「高亮不出现」——**不报错、不崩溃**。
//! 所以必须有一条端到端像素测试。
//!
//! # 判定方式
//!
//! 一行白字（`color`）+ 亮黄字（`lit_color`），`lit_fraction` 给 0.5。
//! 找一个**亮黄像素**（说明前半段用了 `lit_color`）和一个**白色像素**
//! （说明后半段用了 `color`）。两者缺一就说明擦亮没生效。
//!
//! 只用「亮黄」不用「具体坐标」判，是因为字形覆盖的像素位置随字体变化；
//! 但**颜色**是确定的 —— 这正是擦亮要验的东西。

use meowody_core::Rect;
use meowody_render::{GpuContext, Rgba8, Scene, TextItem};

const W: u32 = 240;
const H: u32 = 64;
/// 亮黄（已唱）。刻意选一个和白色在**任何通道上都不相同**的颜色，
/// 这样「颜色判据」不会因为抗锯齿混色而误判成白。
const LIT: Rgba8 = Rgba8::rgba(255, 200, 0, 255);
/// 白（未唱）。
const REST: Rgba8 = Rgba8::rgba(255, 255, 255, 255);

fn gpu() -> GpuContext {
    GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）")
}

/// 取一个像素的 BGRA（目标格式是 BGRA8 预乘）。
fn bgra(f: &meowody_render::Frame, x: u32, y: u32) -> (u8, u8, u8, u8) {
    let i = (y * f.stride + x * 4) as usize;
    (f.pixels[i], f.pixels[i + 1], f.pixels[i + 2], f.pixels[i + 3])
}

/// 帧里有没有「接近 LIT 的色」的像素（黄：B 低、R 高）。
///
/// 判据放宽到「B < 128 且 R > 200 且不透明」，容抗锯齿边缘的混色。
fn has_lit_pixels(f: &meowody_render::Frame) -> bool {
    for y in 0..f.height {
        for x in 0..f.width {
            let (b, _g, r, a) = bgra(f, x, y);
            // 预乘 alpha 下，未乘回原色。白色在预乘后三通道相等；
            // 黄色（255,200,0）预乘后 r > g > b 且 b 明显偏低。
            if a > 40 && r > 150 && b < 110 && r as i32 - b as i32 > 60 {
                return true;
            }
        }
    }
    false
}

/// 帧里有没有「接近白色」的像素（三通道接近且不透明）。
fn has_white_pixels(f: &meowody_render::Frame) -> bool {
    for y in 0..f.height {
        for x in 0..f.width {
            let (b, g, r, a) = bgra(f, x, y);
            if a > 200 && b > 200 && g > 200 && r > 200 {
                return true;
            }
        }
    }
    false
}

/// 场景：一行「一半亮黄、一半白」的文字。
fn half_lit_scene() -> Scene {
    let mut scene = Scene::new(W, H);
    scene.push_rect(0, 0, W as i32, H as i32, Rgba8::rgba(0, 0, 0, 1));
    scene.push_text(
        TextItem::new("一二三四五六", 28.0, 34.0, REST, Rect::from_xywh(8, 12, 220, 40))
            .with_single_line(true)
            .with_karaoke(0.5, LIT),
    );
    scene
}

/// **核心验收**：`lit_fraction = 0.5` 时半行是亮色、半行是白色。
#[test]
fn karaoke_splits_the_line_into_two_colors() {
    let mut gpu = gpu();
    let frame = gpu.render(&half_lit_scene()).expect("渲染失败");

    assert!(
        has_lit_pixels(&frame),
        "整帧找不到已唱的亮色像素 —— `set_rich_text` 没生效，\
         或者 `lit_color` 没被用上（擦亮的第一个断点）"
    );
    assert!(
        has_white_pixels(&frame),
        "整帧找不到未唱的白色像素 —— 整行都被涂成了亮色，\
         `karaoke_split` 的切点算成了「全亮」"
    );
}

/// `lit_fraction = 0` 时一个字都不该亮（整行白色）。
///
/// # 为什么这条重要
///
/// 「刚开始唱」是最常出现的一帧（每句歌词的第 0 毫秒）。若 `ceil` 用错方向
/// 或切点算成 0，这一帧会整行亮起 —— 观感上是「歌词一出来就已经唱完了」。
#[test]
fn zero_fraction_lights_nothing() {
    let mut gpu = gpu();
    let mut scene = Scene::new(W, H);
    scene.push_rect(0, 0, W as i32, H as i32, Rgba8::rgba(0, 0, 0, 1));
    scene.push_text(
        TextItem::new("一二三", 28.0, 34.0, REST, Rect::from_xywh(8, 12, 220, 40))
            .with_single_line(true)
            .with_karaoke(0.0, LIT),
    );
    let frame = gpu.render(&scene).expect("渲染失败");
    assert!(has_white_pixels(&frame), "整行应仍是白色");
    assert!(!has_lit_pixels(&frame), "`lit_fraction = 0` 不该出现任何亮色像素");
}

/// `lit_fraction = 1` 时整行全亮、没有白字。
#[test]
fn full_fraction_lights_everything() {
    let mut gpu = gpu();
    let mut scene = Scene::new(W, H);
    scene.push_rect(0, 0, W as i32, H as i32, Rgba8::rgba(0, 0, 0, 1));
    scene.push_text(
        TextItem::new("一二三", 28.0, 34.0, REST, Rect::from_xywh(8, 12, 220, 40))
            .with_single_line(true)
            .with_karaoke(1.0, LIT),
    );
    let frame = gpu.render(&scene).expect("渲染失败");
    assert!(has_lit_pixels(&frame), "整行应全亮");
    assert!(
        !has_white_pixels(&frame),
        "`lit_fraction = 1` 不该留下白字（切点必须到行尾）"
    );
}

/// 没有 `with_karaoke` 时整行用 `color`，**行为与 v0.3 完全一致**。
///
/// # 这条是「不回归」的钉子
///
/// 加了新字段之后，若 `lit_fraction` 的默认值写成了 `Some(0.0)`，
/// 所有歌词都会变成「一个字都不亮」——那就是整首歌都不显示歌词。
#[test]
fn without_karaoke_the_line_is_single_colored() {
    let mut gpu = gpu();
    let mut scene = Scene::new(W, H);
    scene.push_rect(0, 0, W as i32, H as i32, Rgba8::rgba(0, 0, 0, 1));
    scene.push_text(TextItem::new("一二三", 28.0, 34.0, REST, Rect::from_xywh(8, 12, 220, 40)).with_single_line(true));
    let frame = gpu.render(&scene).expect("渲染失败");
    assert!(has_white_pixels(&frame), "没设擦亮时应正常显示白字");
    assert!(!has_lit_pixels(&frame), "没设擦亮时不该出现亮色");
}
