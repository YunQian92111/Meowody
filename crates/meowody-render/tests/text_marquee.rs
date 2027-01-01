// SPDX-License-Identifier: GPL-3.0-only
//! AC-5.5：当前行超长时必须能滚到「末端可见」。
//!
//! # 为什么这条测试必须存在
//!
//! 只做 `Overflow::Clip` 的裁切时，长句子的结尾**永远看不到**——
//! 而单元测试（`PreparedArea::left()` 的算术）只能验证「偏移量算得对」，
//! 验证不到「滚完之后末端真的出现在矩形里」。
//!
//! 这条测试用真实 GPU 渲染，直接比较两张图的**右边界像素**：
//! 不滚时右边界是空的（内容全被裁掉），滚到底时右边界必须有文字。
//! 如果哪天有人把 `scroll_px` 的夹取上限写错（比如夹到 `measured_w` 而不是
//! `measured_w - rect.w`），末端就会滑出矩形，这条测试立刻变红。
//!
//! 需要可用 GPU（AC-NF2.4 的前提）；没有设备时应当**失败**而不是跳过。

use meowody_core::Rect;
use meowody_render::{GpuContext, Overflow, Rgba8, Scene, TextItem};

/// 一个远超矩形宽度的句子（保证一定需要滚动）。
const LONG_LINE: &str = "今天我 寒夜里看雪飘过 怀着冷却了的心窝飘远方 风雨里追赶 雾里分不清影踪";

/// 数某条竖线上的非背景像素（背景是纯色 `(30,30,30)`）。
fn bright_in_column(frame: &meowody_render::Frame, x: u32, h: u32) -> usize {
    let mut n = 0;
    for y in 0..h as usize {
        let o = y * frame.stride as usize + x as usize * 4;
        let (b, g, r, a) = (
            frame.pixels[o],
            frame.pixels[o + 1],
            frame.pixels[o + 2],
            frame.pixels[o + 3],
        );
        if a > 0 && (r as u32 + g as u32 + b as u32) > 120 {
            n += 1;
        }
    }
    n
}

fn render(w: u32, h: u32, rect: Rect, scroll_px: f32) -> meowody_render::Frame {
    let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");
    let mut scene = Scene::new(w, h);
    // 纯色底：避免「透明背景上数像素」把 DWM 合成的差异算进来。
    scene.push_rect(0, 0, w as i32, h as i32, Rgba8::rgba(30, 30, 30, 255));
    scene.push_text(
        TextItem::new(LONG_LINE, 16.0, 20.0, Rgba8::rgba(255, 255, 255, 255), rect)
            .with_overflow(Overflow::Clip)
            .with_single_line(true)
            .with_scroll_px(scroll_px),
    );
    gpu.render(&scene).expect("渲染失败")
}

/// 不滚时：内容从左边开始，右边界附近应当是空的。
#[test]
fn without_scroll_the_end_is_clipped_away() {
    let (w, h) = (240u32, 32u32);
    let rect = Rect::from_xywh(0, 4, w as i32, 24);
    let frame = render(w, h, rect, 0.0);
    // 最右边 6 列：长句的开头根本到不了这里。
    let right: usize = (w - 6..w).map(|x| bright_in_column(&frame, x, h)).sum();
    let left: usize = (0..6).map(|x| bright_in_column(&frame, x, h)).sum();
    assert!(left > 0, "不滚时左边界必须有文字（left={left}）");
    assert!(
        right < left,
        "不滚时长句的右边界不该有内容（left={left} right={right}）：裁切没生效"
    );
}

/// 滚到底时：**右边界必须有文字**——这就是「末端可见」。
#[test]
fn scrolling_to_the_end_makes_the_tail_visible() {
    let (w, h) = (240u32, 32u32);
    let rect = Rect::from_xywh(0, 4, w as i32, 24);
    // 给一个远超需要的偏移：`prepare` 会夹到 `measured_w - rect.w`。
    let frame = render(w, h, rect, 100_000.0);
    let right: usize = (w - 6..w).map(|x| bright_in_column(&frame, x, h)).sum();
    assert!(
        right > 0,
        "滚到底后右边界仍有内容缺失（right={right}）：夹取上限算错了，末端永远看不到"
    );
}

/// 偏移被夹住：给 1 亿和给 10 万渲染结果必须**逐像素相同**。
#[test]
fn scroll_offset_is_clamped_to_the_content_width() {
    let (w, h) = (240u32, 32u32);
    let rect = Rect::from_xywh(0, 4, w as i32, 24);
    let a = render(w, h, rect, 100_000.0);
    let b = render(w, h, rect, 100_000_000.0);
    assert_eq!(a.stride, b.stride);
    assert_eq!(a.pixels, b.pixels, "超大偏移没有被夹住：末端会滑出矩形变成空白");
}

/// 真实几何：左侧竖排任务栏 48×360，歌词当前行 26 宽 × 144 高（v0.3 尺寸）。
///
/// # 这条测试在 v0.3 里被彻底重写，原因值得记下来
///
/// 旧版本名叫 `real_vertical_geometry_scrolls_long_lyrics`，但**名不副实**：
/// 它用 `Rect::from_xywh(24, 227, 24, 133)` 的横排几何（没有 `.with_vertical(true)`），
/// 测的是「横向滚动」在窄矩形里的表现。v0.3 把竖排改成真竖向滚动之后，
/// 这条测试的语义就失效了 —— 保留它等于留一条永远绿、但什么都不证明的假证据。
///
/// # 竖排滚动的可观察判据与横排不同
///
/// 横排看「右边界有没有字」，竖排得看「**上边界有没有字**」：
/// 滚到底时内容整体上移，矩形顶部应当是空的、底部仍有字。
/// 如果用「底部有没有字」判，滚动前后都是 true（第一屏最后一个字恰好贴着底边），
/// 根本区分不出滚没滚。
#[test]
fn real_vertical_geometry_scrolls_long_lyrics() {
    let (w, h) = (48u32, 360u32);
    // 与 `build_lyrics` 里 96 dpi 左侧竖排的 `l.lyrics_cur` 一致。
    let rect = Rect::from_xywh(22, 216, 26, 144);
    // **不带空格**：一屏正好 12 格，空格没有墨迹，会把「底部必须有字」这条
    // 判据变成碰运气（第 12 格正好是空格时 bot0=0，实测踩过）。
    let long = "今天我寒夜里看雪飘过怀着冷却了的心窝飘远方";

    let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");

    let mut frame_at = |scroll: f32| -> meowody_render::Frame {
        // 竖排文字项本身就是最终坐标系，不需要整幅旋转。
        let mut scene = Scene::new(w, h);
        scene.push_rect(0, 0, w as i32, h as i32, Rgba8::rgba(30, 30, 30, 255));
        scene.push_text(
            TextItem::new(long, 12.0, 12.0, Rgba8::WHITE, rect)
                .with_vertical(true)
                .with_single_line(true)
                .with_overflow(Overflow::Clip)
                .with_scroll_px(scroll),
        );
        gpu.render(&scene).expect("渲染失败")
    };

    /// 取矩形内某几行、整条带宽的 RGBA 字节。
    fn band(f: &meowody_render::Frame, ys: std::ops::Range<usize>) -> Vec<u8> {
        let mut out = Vec::new();
        for y in ys {
            let o = y * f.stride as usize + 22 * 4;
            out.extend_from_slice(&f.pixels[o..o + 26 * 4]);
        }
        out
    }
    // 某个波段里的亮像素数（背景是 (30,30,30)）。
    let bright = |f: &meowody_render::Frame, ys: std::ops::Range<usize>| -> usize {
        band(f, ys)
            .chunks(4)
            .filter(|p| p[3] > 0 && p[0] as u32 + p[1] as u32 + p[2] as u32 > 120)
            .count()
    };

    let f0 = frame_at(0.0);
    let f1 = frame_at(100_000.0);

    assert!(bright(&f0, 216..228) > 0, "不滚时矩形顶部必须有字（第一屏的第一个字）");
    assert!(bright(&f1, 348..360) > 0, "滚到底后矩形底部必须有字：句尾必须能看到");

    // # 判据不是「滚到底后顶部应当变空」——那在数学上不可能
    //
    // 夹取上限是 `measured_h - rect.h`，所以滚到底时内容**末端刚好贴齐矩形底边**。
    // 只要内容比窗口长，窗口就仍然被填满，顶部永远有字。
    // （最初这条测试就是这么写的，实测 top1=52 直接证伪了这个直觉。）
    //
    // 真正能区分「滚了」与「没滚」的是**顶部那格换成哪个字**：
    // 不滚时顶部是第 1 个字，滚到底时顶部是第 9 个字往后。
    // 字形不同 ⇒ 像素必然不同。所以这里做像素级比较，而不是数亮点。
    assert_ne!(
        band(&f0, 216..228),
        band(&f1, 216..228),
        "滚到底后矩形顶部还是同一个字：竖向滚动完全没生效（v0.3 之前就是这个症状）"
    );

    // 中间也应当变了：证明整列内容都在上移，而不是只有顶部一格碰巧不同。
    assert_ne!(
        band(&f0, 280..292),
        band(&f1, 280..292),
        "矩形中段内容没变，说明只有局部被改动而不是整列上移"
    );

    // 超大偏移必须被夹住：否则末端会滑出矩形变成空白。
    let huge = frame_at(100_000_000.0);
    assert_eq!(f1.pixels, huge.pixels, "超大竖向偏移没有被夹住，末端会滑出矩形");
}

/// v0.3：竖排**一句只占一列**，超长不折第二列（用户裁决 m08055）。
///
/// # 判据为什么看「第二列区域有没有墨迹」
///
/// 带宽 26 Epx、字号 12 Epx —— 旧实现 `cols = floor(26/12) = 2`，会折成两列：
/// 第一列占 x=22..34、第二列占 x=34..46。单列之后第二列区域必须**一个亮点都没有**。
/// 这个判据只依赖像素，不依赖内部字段，改回多列时必然红。
#[test]
fn vertical_single_column_no_wrap() {
    let (w, h) = (48u32, 360u32);
    let rect = Rect::from_xywh(22, 216, 26, 144);
    // 长度超过一屏（12 字）⇒ 旧实现会折到第二列。
    let long = "今天我寒夜里看雪飘过怀着冷却了的心窝飘远方";

    let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");
    let mut scene = Scene::new(w, h);
    scene.push_rect(0, 0, w as i32, h as i32, Rgba8::rgba(30, 30, 30, 255));
    scene.push_text(
        TextItem::new(long, 12.0, 12.0, Rgba8::WHITE, rect)
            .with_vertical(true)
            .with_single_line(true)
            .with_overflow(Overflow::Clip),
    );
    let f = gpu.render(&scene).expect("渲染失败");

    // 第二列区域：x = 34..48（第一列只到 22+12=34）。
    let mut second_col_bright = 0usize;
    for y in 216..360usize {
        for x in 34..48usize {
            let o = y * f.stride as usize + x * 4;
            if f.pixels[o + 3] > 0
                && f.pixels[o]
                    .saturating_add(f.pixels[o + 1])
                    .saturating_add(f.pixels[o + 2])
                    > 120
            {
                second_col_bright += 1;
            }
        }
    }
    assert_eq!(
        second_col_bright, 0,
        "第二列区域有 {second_col_bright} 个亮点：竖排又折成多列了（v0.3 要求一句只占一列）"
    );

    // 第一列必须有字（否则上面那条 0 是因为整屏都没画）。
    let mut first_col_bright = 0usize;
    for y in 216..360usize {
        for x in 22..34usize {
            let o = y * f.stride as usize + x * 4;
            if f.pixels[o + 3] > 0
                && f.pixels[o]
                    .saturating_add(f.pixels[o + 1])
                    .saturating_add(f.pixels[o + 2])
                    > 120
            {
                first_col_bright += 1;
            }
        }
    }
    assert!(first_col_bright > 0, "第一列也没字：整屏都没画，上面的 0 不算数");
}
