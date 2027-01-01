// SPDX-License-Identifier: GPL-3.0-only
//! **同一文字层连续两帧**的逐字擦亮验收（真机缺陷回归，用户 2026-12-11）。
//!
//! # 为什么 `karaoke.rs` 那批测试抓不到这个缺陷
//!
//! 那批测试每条都是「新建 `GpuContext` → 渲一帧 → 断言」。
//! 而 `TextLayer::layout_cache` 的键 [`LayoutKey`] **不含擦亮切点**
//! （`lit_fraction` 不在键里 —— 这是刻意的，见 `text.rs` 的「为什么擦亮不影响缓存键」：
//! 切点每帧都变，进键等于每帧重新排版）。
//!
//! 于是「每帧重排」这个假设只在**缓存为空的第一帧**成立。真机上同一句歌词
//! 在 20 Hz 下要重复 50–100 帧，全部命中换行那一帧排好的旧版 ——
//! **擦亮颜色被冻在行首，屏幕上逐字推进完全看不见**。
//!
//! 真机取证（连拍 14 帧并与日志 at_ms 同步）：理论进度 0.171→0.673 一路涨，
//! 而截图上「已唱像素数」恒定 8176 不动。
//!
//! # 这条测试的形状
//!
//! 同一个 `GpuContext`、同一行文本、同一个矩形，只把 `lit_fraction` 从
//! 0.25 推到 0.85，断言亮色像素**明显增多**。修复前第二帧与第一帧像素数
//! 完全相同 ⇒ 红。

use meowody_core::Rect;
use meowody_render::{Frame, GpuContext, Rgba8, Scene, TextItem};

const W: u32 = 240;
const H: u32 = 64;
/// 亮黄（已唱）。与 `karaoke.rs` 同色：任何通道都与白不同，抗锯齿不会误判。
const LIT: Rgba8 = Rgba8::rgba(255, 200, 0, 255);
/// 白（未唱）。
const REST: Rgba8 = Rgba8::rgba(255, 255, 255, 255);

fn scene_with_fraction(f: f32) -> Scene {
    let mut s = Scene::new(W, H);
    s.push_rect(0, 0, W as i32, H as i32, Rgba8::rgba(0, 0, 0, 1));
    s.push_text(
        TextItem::new("一二三四五六七八", 28.0, 34.0, REST, Rect::from_xywh(8, 12, 220, 40))
            .with_single_line(true)
            .with_karaoke(f, LIT),
    );
    s
}

/// 数「亮黄」像素的个数（判据同 `karaoke.rs::has_lit_pixels`）。
fn count_lit(f: &Frame) -> usize {
    let mut n = 0;
    for y in 0..f.height {
        for x in 0..f.width {
            let i = (y * f.stride + x * 4) as usize;
            let (b, _g, r, a) = (f.pixels[i], f.pixels[i + 1], f.pixels[i + 2], f.pixels[i + 3]);
            if a > 40 && r > 150 && b < 110 && r as i32 - b as i32 > 60 {
                n += 1;
            }
        }
    }
    n
}

/// **同一文字层推进切点，亮色像素必须跟着增长。**
#[test]
fn karaoke_advances_across_frames_on_one_layer() {
    let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");

    let first = gpu.render(&scene_with_fraction(0.25)).expect("第一帧渲染失败");
    let n_first = count_lit(&first);
    let second = gpu.render(&scene_with_fraction(0.85)).expect("第二帧渲染失败");
    let n_second = count_lit(&second);

    assert!(n_first > 0, "第一帧就该有已唱像素（25% ≈ 2 个字）");
    assert!(
        n_second > n_first * 2,
        "切点从 0.25 推到 0.85，亮色像素应从 {n_first} 增长到约 3 倍以上，实际 {n_second} \
         —— 相等说明排版缓存把颜色冻在了第一帧（LayoutKey 不含切点，而 layout 结果里含颜色）"
    );
}

/// 反向：切点**退回**去，亮色像素必须减少（不能只增不减地卡住）。
#[test]
fn karaoke_recedes_across_frames_on_one_layer() {
    let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");

    let bright = gpu.render(&scene_with_fraction(0.85)).expect("渲染失败");
    let n_bright = count_lit(&bright);
    let dim = gpu.render(&scene_with_fraction(0.25)).expect("渲染失败");
    let n_dim = count_lit(&dim);

    assert!(n_bright > 0, "前提：85% 时应有大量已唱像素");
    assert!(
        n_dim * 2 < n_bright,
        "切点从 0.85 退回 0.25，亮色像素应明显减少：{n_bright} → {n_dim}"
    );
}
