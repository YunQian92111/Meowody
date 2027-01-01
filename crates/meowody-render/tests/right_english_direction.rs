// SPDX-License-Identifier: GPL-3.0-only
//! 右侧任务栏的英文歌词旋转段必须与左侧同向，且长句跑马灯方向一致。
//!
//! # 背景
//!
//! 右侧任务栏的旋转层默认是逆时针 `-90°`（hover 时间小字等跟随场景朝向）。
//! 早期英文歌词旋转段（`Segment::Rotated`，`vertical = false`）也跟随场景走
//! `-90°`，导致右侧英文歌词上下颠倒、长句跑马灯与左侧反向；而中文歌词走
//! 直立层，一直是正确的。
//!
//! 修复后英文歌词旋转段用 `with_rotation_override(90)` 固定顺时针 `+90°`：
//! 放在右侧时渲染结果应与左侧（场景 `+90°`、无覆盖）逐像素一致；右侧的 hover
//! 时间仍走 `-90°` 层且能与英文段同帧出现（两层顶点缓冲互不覆盖）。
//!
//! 这些是端到端像素测试：只验证 `rotated_direction` 的数学不够——真正要证明的是
//! 「右侧英文看起来和左侧一样」「滚动方向一样」「同帧两层都画得出来」。

use meowody_core::Rect;
use meowody_render::{Frame, GpuContext, Rgba8, Scene, TextItem};

const W: u32 = 48;
const H: u32 = 360;

fn bright_pixels(frame: &Frame, w: u32, h: u32) -> usize {
    let mut n = 0;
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
                n += 1;
            }
        }
    }
    n
}

/// 逐行亮像素数剖面（屏幕 y → 计数）。
fn row_profile(frame: &Frame, w: u32, h: u32) -> Vec<usize> {
    let mut rows = vec![0usize; h as usize];
    for (y, row) in rows.iter_mut().enumerate() {
        for x in 0..w as usize {
            let o = y * frame.stride as usize + x * 4;
            let (b, g, r, a) = (
                frame.pixels[o],
                frame.pixels[o + 1],
                frame.pixels[o + 2],
                frame.pixels[o + 3],
            );
            if a > 0 && r > 60 && (r as u32 + g as u32 + b as u32) > 240 {
                *row += 1;
            }
        }
    }
    rows
}

/// 两帧之间沿屏幕 y 的最佳平移量 `s`：`b[y] ≈ a[y + s]`。
///
/// `s > 0` ⇒ 内容相对 `a` 向上移了 `s` 像素；`s < 0` ⇒ 向下移了。
/// 只在 `band` 行内比较（避开槽位上下沿的裁切边界），取得分最高的位移。
fn best_vertical_shift(a: &Frame, b: &Frame, w: u32, h: u32, max_shift: i32, band: std::ops::Range<usize>) -> i32 {
    let pa = row_profile(a, w, h);
    let pb = row_profile(b, w, h);
    let mut best = (i64::MAX, 0i32);
    for s in -max_shift..=max_shift {
        let mut cost = 0i64;
        for y in band.clone() {
            let ya = y as i32 + s;
            if ya < 0 || ya >= h as i32 {
                continue;
            }
            cost += (pb[y] as i64 - pa[ya as usize] as i64).abs();
        }
        if cost < best.0 {
            best = (cost, s);
        }
    }
    best.1
}

fn frame_diff(a: &Frame, b: &Frame, w: u32, h: u32) -> usize {
    let mut bad = 0usize;
    for y in 0..h as usize {
        for x in 0..w as usize {
            let oa = y * a.stride as usize + x * 4;
            let ob = y * b.stride as usize + x * 4;
            let d = (0..4)
                .map(|k| (a.pixels[oa + k] as i32 - b.pixels[ob + k] as i32).abs())
                .max()
                .unwrap_or(0);
            if d > 24 {
                bad += 1;
            }
        }
    }
    bad
}

fn bg_scene(rotation: i32) -> Scene {
    let mut scene = Scene::new(W, H).with_rotation(rotation);
    scene.push_rect(0, 0, W as i32, H as i32, Rgba8::rgba(24, 28, 40, 255));
    scene
}

fn english_run(rect: Rect, scroll_px: f32, override_deg: Option<i32>) -> TextItem {
    let mut item = TextItem::new("Hello world", 18.0, 22.0, Rgba8::rgba(240, 240, 240, 255), rect)
        .with_single_line(true)
        .with_scroll_px(scroll_px);
    if let Some(deg) = override_deg {
        item = item.with_rotation_override(deg);
    }
    item
}

/// 右侧英文旋转段（场景 -90 + 覆盖 +90）必须与左侧（场景 +90、无覆盖）逐像素一致。
#[test]
fn right_english_run_renders_identically_to_left() {
    let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");
    let rect = Rect::from_xywh(8, 100, 30, 200);

    let mut left = bg_scene(90);
    left.push_text(english_run(rect, 0.0, None));
    let left_frame = gpu.render(&left).expect("左侧渲染失败");

    let mut right = bg_scene(-90);
    right.push_text(english_run(rect, 0.0, Some(90)));
    let right_frame = gpu.render(&right).expect("右侧渲染失败");

    assert!(
        bright_pixels(&left_frame, W, H) > 150,
        "前提不成立：左侧英文旋转段本身没画出来"
    );
    let bad = frame_diff(&left_frame, &right_frame, W, H);
    assert_eq!(
        bad, 0,
        "右侧英文歌词旋转段与左侧不一致（{bad} 像素差异）：右侧英文朝向仍然反了"
    );
}

/// 右侧英文长句跑马灯：滚动方向必须与左侧一致（向左滚动时字沿屏幕 y 上移）。
///
/// 同时验证旧行为（右侧 -90 不覆盖）确实相反——否则这条测试拦不住回归。
#[test]
fn right_english_marquee_scrolls_same_direction_as_left() {
    let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");
    let rect = Rect::from_xywh(8, 120, 30, 240);
    // 文本必须明显超出槽位宽度（长边 240 Px）才会真的触发跑马灯滚动。
    let long_line = "This is a very long English lyric line that keeps scrolling along the bar";
    let make = |rotation: i32, override_deg: Option<i32>, s: f32| {
        let mut item = TextItem::new(long_line, 18.0, 22.0, Rgba8::rgba(240, 240, 240, 255), rect)
            .with_single_line(true)
            .with_scroll_px(s);
        if let Some(deg) = override_deg {
            item = item.with_rotation_override(deg);
        }
        let mut scene = bg_scene(rotation);
        scene.push_text(item);
        scene
    };
    let scroll = 20.0f32;
    let band = 150..330usize;

    let render = |gpu: &mut GpuContext, rotation: i32, override_deg: Option<i32>, s: f32| {
        let scene = make(rotation, override_deg, s);
        gpu.render(&scene).expect("渲染失败")
    };

    let left0 = render(&mut gpu, 90, None, 0.0);
    let left1 = render(&mut gpu, 90, None, scroll);
    let right0 = render(&mut gpu, -90, Some(90), 0.0);
    let right1 = render(&mut gpu, -90, Some(90), scroll);

    assert!(
        frame_diff(&left0, &left1, W, H) > 500,
        "前提不成立：长句跑马灯没有真的滚动（左 0px vs 20px 差异过小）"
    );
    assert_eq!(frame_diff(&left0, &right0, W, H), 0, "滚动为 0 时右侧英文应与左侧一致");
    assert_eq!(frame_diff(&left1, &right1, W, H), 0, "滚动 20px 后右侧英文应与左侧一致");

    // 左侧（顺时针 +90）：滚动把字沿屏幕 y 向上推 s = +20。
    let left_shift = best_vertical_shift(&left0, &left1, W, H, 30, band.clone());
    assert!(
        (left_shift - 20).abs() <= 1,
        "左侧（顺时针 +90）跑马灯应沿屏幕 y 上移 20px，实测位移 {left_shift}"
    );
    let right_shift = best_vertical_shift(&right0, &right1, W, H, 30, band.clone());
    assert_eq!(
        right_shift, left_shift,
        "右侧英文长句跑马灯滚动方向与左侧不一致：左 {left_shift}，右 {right_shift}"
    );

    // 旧行为对照：右侧 -90 不覆盖时，滚动把字往屏幕下方推（s = -20）。
    let old0 = render(&mut gpu, -90, None, 0.0);
    let old1 = render(&mut gpu, -90, None, scroll);
    let old_shift = best_vertical_shift(&old0, &old1, W, H, 30, band);
    assert!(
        (old_shift + 20).abs() <= 1,
        "对照前提不成立：右侧旧行为应该向下滚 20px（实测 {old_shift}）"
    );
    assert_ne!(
        frame_diff(&left1, &old1, W, H),
        0,
        "对照前提不成立：旧行为应与左侧可区分"
    );
}

/// 右侧同一帧同时有英文歌词旋转段（覆盖 +90）与 hover 时间（默认 -90）：
/// 两组必须都画得出来，不能因为共用一个 glyphon 顶点缓冲而互相覆盖。
#[test]
fn right_english_run_and_hover_time_both_draw_in_same_frame() {
    let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");
    let run_rect = Rect::from_xywh(8, 40, 30, 170);
    let time_rect = Rect::from_xywh(8, 250, 32, 44);

    let render_run = |gpu: &mut GpuContext| {
        let mut scene = bg_scene(-90);
        scene.push_text(english_run(run_rect, 0.0, Some(90)));
        gpu.render(&scene).expect("渲染失败")
    };
    let render_time = |gpu: &mut GpuContext| {
        let mut scene = bg_scene(-90);
        scene.push_text(
            TextItem::new("1:23", 11.0, 11.0, Rgba8::rgba(230, 230, 230, 255), time_rect)
                .with_single_line(true)
                .with_align_ratio(1.0),
        );
        gpu.render(&scene).expect("渲染失败")
    };
    let run_only = render_run(&mut gpu);
    let time_only = render_time(&mut gpu);

    let mut mixed_scene = bg_scene(-90);
    mixed_scene.push_text(english_run(run_rect, 0.0, Some(90)));
    mixed_scene.push_text(
        TextItem::new("1:23", 11.0, 11.0, Rgba8::rgba(230, 230, 230, 255), time_rect)
            .with_single_line(true)
            .with_align_ratio(1.0),
    );
    let mixed = gpu.render(&mixed_scene).expect("混合渲染失败");

    let run_bright = bright_pixels(&run_only, W, H);
    let time_bright = bright_pixels(&time_only, W, H);
    let mixed_bright = bright_pixels(&mixed, W, H);
    assert!(run_bright > 150, "前提不成立：英文段单独没画出来（{run_bright}）");
    assert!(time_bright > 20, "前提不成立：hover 时间单独没画出来（{time_bright}）");
    assert!(
        mixed_bright + 20 >= run_bright + time_bright,
        "同帧两组旋转文字没有同时画出：混合 {mixed_bright}，英文段 {run_bright} + hover {time_bright}"
    );

    // 上半区只能是英文段，下半区只能是 hover 时间：证明两组各在正确的屏幕位置。
    let upper = bright_pixels_in_rows(&mixed, W, 0..230);
    let lower = bright_pixels_in_rows(&mixed, W, 230..H as usize);
    assert!(upper > 150, "英文段在混合帧里丢失（upper={upper}）");
    assert!(lower > 20, "hover 时间在混合帧里丢失（lower={lower}）");
}

fn bright_pixels_in_rows(frame: &Frame, w: u32, rows: std::ops::Range<usize>) -> usize {
    let mut n = 0;
    for y in rows {
        for x in 0..w as usize {
            let o = y * frame.stride as usize + x * 4;
            let (b, g, r, a) = (
                frame.pixels[o],
                frame.pixels[o + 1],
                frame.pixels[o + 2],
                frame.pixels[o + 3],
            );
            if a > 0 && r > 60 && (r as u32 + g as u32 + b as u32) > 240 {
                n += 1;
            }
        }
    }
    n
}
