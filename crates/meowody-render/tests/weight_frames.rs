// SPDX-License-Identifier: GPL-3.0-only
//! **字重不能共享排版缓存**的验收（P0-C 回归）。
//!
//! # 这条挡的是什么
//!
//! `TextItem::weight` 影响 `Attrs`，进而影响**排版结果本身**（字形来自粗体
//! 面还是常规面）。而 `TextLayer::layout_cache` 的键 `LayoutKey` 里
//! 我一开始**忘了加 `weight`** —— 与 `lit_split` 那条真机缺陷完全同一个形状：
//!
//! - `lit_split`：颜色烘进 `glyph.color`，不进键 ⇒ 冻结在行首（已修）
//! - `weight_key`：字重进 `Attrs`，不进键 ⇒ 粗细冻结在首次排版的档位（本条）
//!
//! 后果是静默的：屏幕上只是「当前行没变粗」，没有崩溃、没有错位。
//! 单帧测试也抓不到 —— 每条用例都新建 GPU，缓存永远是空的，
//! 「命中旧条目」这个前提根本不存在。所以必须**同一个 GpuContext 连渲两帧**
//! 且两帧文字内容完全相同、只有字重不同。
//!
//! # 判据
//!
//! 用「墨迹像素数」：粗体同一段文字在同一字号下墨迹更多。只要第二帧与第一帧
//! 的墨迹数**不同**，就说明排版没有被缓存冻住。不依赖具体字体是否有真正
//! 的粗体面 —— 若系统只有常规面，两帧墨迹相同是**正确**结果，
//! 那时本条会红并提示「可能没有粗体面」，需要人工确认，而不是假装通过。

use meowody_core::Rect;
use meowody_render::{Frame, GpuContext, Rgba8, Scene, TextItem};

const W: u32 = 260;
const H: u32 = 64;
const FG: Rgba8 = Rgba8::rgba(255, 255, 255, 255);

fn scene_with(bold: bool) -> Scene {
    let mut s = Scene::new(W, H);
    s.push_rect(0, 0, W as i32, H as i32, Rgba8::rgba(0, 0, 0, 1));
    let mut item =
        TextItem::new("一二三四五六七八", 28.0, 34.0, FG, Rect::from_xywh(8, 12, 240, 40)).with_single_line(true);
    if bold {
        item = item.with_emphasis();
    }
    s.push_text(item);
    s
}

/// 数「够亮」的像素（白的任何抗锯齿中间值都算墨迹）。
fn count_ink(f: &Frame) -> usize {
    let mut n = 0;
    for y in 0..f.height {
        for x in 0..f.width {
            let i = (y * f.stride + x * 4) as usize;
            let (b, _g, r, a) = (f.pixels[i], f.pixels[i + 1], f.pixels[i + 2], f.pixels[i + 3]);
            if a > 40 && (r as u32 + b as u32) > 120 {
                n += 1;
            }
        }
    }
    n
}

/// **同一文字层先排常规体、再排粗体**：墨迹必须变多。
///
/// 证伪：把 `LayoutKey` 里的 `weight_key: item.weight.0` 改成常量 `0`，
/// 第二帧会命中第一帧的缓存条目 ⇒ 墨迹数与第一帧完全相同 ⇒ 本测试红。
#[test]
fn weight_is_not_frozen_by_the_layout_cache() {
    let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");

    let normal = gpu.render(&scene_with(false)).expect("常规体帧渲染失败");
    let n_normal = count_ink(&normal);
    assert!(n_normal > 0, "前提：常规体就该画出墨迹");

    let bold = gpu.render(&scene_with(true)).expect("粗体帧渲染失败");
    let n_bold = count_ink(&bold);

    assert_ne!(
        n_normal, n_bold,
        "同一段文字先排常规体（{n_normal} 墨迹像素）再排粗体（{n_bold}），\
         两者相同说明排版被缓存冻住了 —— LayoutKey 少了 weight_key。\
         若确认本机字体没有粗体面，那这是字体问题而非缓存问题，需另行确认"
    );
    assert!(n_bold > n_normal, "粗体的墨迹应**多于**常规体：{n_normal} → {n_bold}");
}

/// 反向顺序：先粗后常，墨迹必须减少（不能只增不减地卡住）。
#[test]
fn normal_after_bold_also_differs() {
    let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");

    let bold = gpu.render(&scene_with(true)).expect("渲染失败");
    let n_bold = count_ink(&bold);
    let normal = gpu.render(&scene_with(false)).expect("渲染失败");
    let n_normal = count_ink(&normal);

    assert!(n_normal < n_bold, "先粗后常，墨迹应减少：{n_bold} → {n_normal}");
}
