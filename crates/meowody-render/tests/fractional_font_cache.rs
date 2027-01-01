// SPDX-License-Identifier: GPL-3.0-only
//! **过渡中间字号不能被排版缓存冻在整数桶首帧**的验收（批次 4b 真机缺陷回归）。
//!
//! # 这条挡的是什么
//!
//! 换行过渡会让新当前行的字号连续插值：`18 → 18.8 → 19.35 → 19.7 → 19.9 → 20`。
//! `LayoutKey` 原来把 `font_px` 截成 `u32`（`item.font_px as u32`）：同一个整数桶
//! （如 19）里**第一帧**排出的字形（19.35px）会被后面 19.7 / 19.9 / 19.98 的帧
//! 原样复用，直到过渡结束、字号落到整 20 才换桶重排。
//!
//! 真机（用户 2026-12-19）：「歌词变过来的时候不流畅，最后会突然变大」。
//! GPU 探针实测结算帧（旧字形 19.35px → 稳态 20px）：墨迹 +12.8%、行宽 +3px、
//! 字顶上跳 1px —— 过渡前半段字没跟着变大，最后才「咯噔」一下。
//!
//! # 为什么必须同一 `GpuContext` 连渲
//!
//! 每条用例都新建 GPU 的话缓存永远是空的，根本走不到「命中桶内首帧」这条路径
//! （与 `tests/weight_frames.rs` 同一课）。这里按真实过渡顺序：同一段文字、
//! 同一字重，只改字号 19.35 → 19.7 → 19.9，三帧必须各自重排。
//!
//! # 证伪
//!
//! 把 `LayoutKey` 的 `font_px_bits: item.font_px.max(1.0).to_bits()` 改回
//! `(item.font_px.max(1.0) as u32).to_bits()`（等价于旧 `as u32` 截断）⇒ 三帧
//! 落进同一个键，墨迹数与字顶完全不变 ⇒ 本测试红。

use meowody_core::Rect;
use meowody_render::{Frame, GpuContext, Rgba8, Scene, TextItem};

const W: u32 = 220;
const H: u32 = 40;
const FG: Rgba8 = Rgba8::rgba(255, 255, 255, 255);
const TEXT: &str = "下一行歌词";

/// 与 `draw_transition_row` 一致：单行、粗体、行高 1.25×字号、槽高 round(字号)。
fn scene_with(font_px: f32) -> Scene {
    let mut s = Scene::new(W, H);
    s.push_rect(0, 0, W as i32, H as i32, Rgba8::rgba(0, 0, 0, 1));
    let item = TextItem::new(
        TEXT,
        font_px,
        font_px * 1.25,
        FG,
        Rect::from_xywh(4, 2, 212, font_px.round() as i32),
    )
    .with_single_line(true)
    .with_emphasis();
    s.push_text(item);
    s
}

/// 墨迹：红通道（前景白色）的加权总量 —— 比「数像素」对 0.35px 的字号差更敏感。
fn ink_sum(f: &Frame) -> u64 {
    let mut sum = 0u64;
    for y in 0..f.height {
        for x in 0..f.width {
            let i = (y * f.stride + x * 4) as usize;
            sum += f.pixels[i + 2] as u64;
        }
    }
    sum
}

/// 亮像素（红通道 > 8）的最上一行。
fn top_row(f: &Frame) -> u32 {
    for y in 0..f.height {
        for x in 0..f.width {
            let i = (y * f.stride + x * 4) as usize;
            if f.pixels[i + 2] > 8 {
                return y;
            }
        }
    }
    f.height
}

/// **同一 `GpuContext` 按过渡顺序连渲 19.35 → 19.7 → 19.9px**：三帧必须各不相同。
///
/// 旧实现里它们同属「19 桶」，三帧墨迹、字顶一模一样（全都是 19.35px 的字形）。
#[test]
fn transition_font_sizes_are_not_frozen_in_their_integer_bucket() {
    let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");

    let sizes = [19.35f32, 19.7, 19.9];
    let mut inks = Vec::new();
    let mut tops = Vec::new();
    for size in sizes {
        let frame = gpu.render(&scene_with(size)).expect("渲染失败");
        inks.push(ink_sum(&frame));
        tops.push(top_row(&frame));
    }

    assert!(inks[0] > 0, "前提：19.35px 就该画出墨迹");
    assert_ne!(
        inks[0], inks[1],
        "同一 GpuContext 连渲 19.35px（墨迹 {}）与 19.7px（墨迹 {}）结果相同 ⇒ \
         过渡中间字号被排版缓存冻在整数桶的首帧（19.35px）里，直到稳态 20px 才重排；\
         LayoutKey 必须按完整 f32 区分字号",
        inks[0], inks[1]
    );
    assert_ne!(
        inks[1], inks[2],
        "19.7px（墨迹 {}）与 19.9px（墨迹 {}）结果相同 ⇒ 后半段仍复用桶内首帧字形",
        inks[1], inks[2]
    );
    assert!(
        inks[0] < inks[1] && inks[1] < inks[2],
        "字号递增，墨迹应递增：{:?}（字顶行 {:?}）",
        inks,
        tops
    );
}
