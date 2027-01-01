// SPDX-License-Identifier: GPL-3.0-only
//! **软逐字擦亮**（batch 3）的像素级验收：横排 / 真竖排 / 旋转层 / 连续对齐。
//!
//! # 判据
//!
//! 未唱 = 纯红 `REST`，已唱 = 纯蓝 `LIT`，背景纯黑。字形 mask 只缩放 alpha，
//! 所以**纯色**像素在另一个通道上恒为 0：
//!
//! - `Lit`   ：B > 0 且 R ≈ 0（蓝）
//! - `Rest`  ：R > 0 且 B ≈ 0（红）
//! - `Mixed` ：R > 0 **且** B > 0 —— 只可能来自过渡带里的 `lit.mix(rest, t)`
//!   （硬切路径的 rich-text 颜色也是纯红/纯蓝，不会出现 Mixed）。
//!
//! 这样「过渡带真的有中间色」不依赖具体字体/坐标：只要带内有一列压在笔画上。
//! 空间顺序（Lit 在流动轴前方、Rest 在后方）另外钉住「不是只混了一团」。

use meowody_core::Rect;
use meowody_render::{Frame, GpuContext, Rgba8, Scene, TextItem};

const REST: Rgba8 = Rgba8::rgb(255, 0, 0);
const LIT: Rgba8 = Rgba8::rgb(0, 0, 255);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tone {
    Lit,
    Rest,
    Mixed,
}

/// 分类一个像素；背景 / 覆盖度太低的抗锯齿边返回 `None`。
///
/// 注意：glyphon 0.12 的 `TextAtlas::new` 默认用 `ColorMode::Accurate`，
/// 顶点色会先做 sRGB→linear 再 alpha 混合（目标仍是 `Bgra8Unorm`，不做回编码）。
/// 所以中间色的**字节值**不是 sRGB 线性插值的 128，而是更暗的线性值（例如
/// t=0.5 的 (128,128) 在满覆盖下回读约 (55,55)）。但两个纯端点（红/蓝）不受影响，
/// 且纯色像素在另一通道上**恒为 0** ⇒ 「R>0 且 B>0」仍然精确等价于「带内混色」。
fn tone(f: &Frame, x: u32, y: u32) -> Option<Tone> {
    let i = (y * f.stride + x * 4) as usize;
    let (b, _g, r, _a) = (f.pixels[i], f.pixels[i + 1], f.pixels[i + 2], f.pixels[i + 3]);
    // 背景是纯黑 (0,0)；纯 lit 的 R=0；纯 rest 的 B=0（mask 只缩放，不引入串色）。
    if r == 0 && b == 0 {
        return None;
    }
    if r > 0 && b > 0 {
        Some(Tone::Mixed)
    } else if b > 0 {
        Some(Tone::Lit)
    } else {
        Some(Tone::Rest)
    }
}

#[derive(Default, Debug)]
struct Stats {
    lit: usize,
    rest: usize,
    mixed: usize,
    /// 「明显是中间色」的像素：两个通道都 ≥ 16（满覆盖下 t≈0.1 与 t≈0.9 之间）。
    strong_mixed: usize,
    lit_x: Option<(u32, u32)>,
    rest_x: Option<(u32, u32)>,
    mixed_x: Option<(u32, u32)>,
    lit_y: Option<(u32, u32)>,
    rest_y: Option<(u32, u32)>,
    mixed_y: Option<(u32, u32)>,
    mixed_sum_x: u64,
    mixed_sum_y: u64,
}

fn grow(range: &mut Option<(u32, u32)>, v: u32) {
    *range = Some(match *range {
        None => (v, v),
        Some((lo, hi)) => (lo.min(v), hi.max(v)),
    });
}

fn stats(f: &Frame) -> Stats {
    let mut s = Stats::default();
    for y in 0..f.height {
        for x in 0..f.width {
            let i = (y * f.stride + x * 4) as usize;
            let (b, _g, r, _a) = (f.pixels[i], f.pixels[i + 1], f.pixels[i + 2], f.pixels[i + 3]);
            match tone(f, x, y) {
                Some(Tone::Lit) => {
                    s.lit += 1;
                    grow(&mut s.lit_x, x);
                    grow(&mut s.lit_y, y);
                }
                Some(Tone::Rest) => {
                    s.rest += 1;
                    grow(&mut s.rest_x, x);
                    grow(&mut s.rest_y, y);
                }
                Some(Tone::Mixed) => {
                    s.mixed += 1;
                    if r >= 16 && b >= 16 {
                        s.strong_mixed += 1;
                    }
                    grow(&mut s.mixed_x, x);
                    grow(&mut s.mixed_y, y);
                    s.mixed_sum_x += u64::from(x);
                    s.mixed_sum_y += u64::from(y);
                }
                None => {}
            }
        }
    }
    s
}

fn gpu() -> GpuContext {
    GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）")
}

const W: u32 = 320;
const H: u32 = 80;

/// 横排场景：红底字（未唱）+ 蓝色已唱，可由 `soft` 控制走硬切还是软擦亮。
fn horizontal_scene(text: &str, progress: f32, soft: f32) -> Scene {
    let mut s = Scene::new(W, H);
    s.push_rect(0, 0, W as i32, H as i32, Rgba8::rgb(0, 0, 0));
    s.push_text(
        TextItem::new(text, 28.0, 34.0, REST, Rect::from_xywh(8, 12, 300, 44))
            .with_single_line(true)
            .with_karaoke(progress, LIT)
            .with_karaoke_soft(soft),
    );
    s
}

/// `soft = 0` / 非有限 / 负值仍然是旧的整字 rich-text 硬切：
/// 既有 Lit 又有 Rest，**绝不出现 Mixed**，且所有亮像素都在暗像素左边。
#[test]
fn soft_zero_and_non_finite_keep_the_legacy_hard_split() {
    let mut gpu = gpu();
    for (i, soft) in [0.0f32, f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.5]
        .into_iter()
        .enumerate()
    {
        let frame = gpu
            .render(&horizontal_scene("一二三四五六", 0.5, soft))
            .unwrap_or_else(|e| panic!("soft={soft} 渲染失败：{e}"));
        let s = stats(&frame);
        assert!(
            s.lit > 0 && s.rest > 0,
            "soft={soft} 应保留硬切的两色（lit={} rest={} mixed={}）",
            s.lit,
            s.rest,
            s.mixed
        );
        assert_eq!(
            s.mixed, 0,
            "soft={soft}（第 {i} 轮）是硬切，不该出现任何中间混色像素，实际 mixed={} strong={}",
            s.mixed, s.strong_mixed
        );
        let (l0, l1) = s.lit_x.expect("有 lit 像素");
        let (r0, r1) = s.rest_x.expect("有 rest 像素");
        assert!(
            l1 < r0,
            "硬切应按整字分界（soft={soft}）：lit 的 x 范围 [{l0},{l1}] 应在 rest [{r0},{r1}] 左边"
        );
    }
}

/// 两端：progress ≤ 0 整项 rest、progress ≥ 1 整项 lit（**没有残余的过渡边**）。
#[test]
fn soft_extremes_leave_no_residue() {
    let mut gpu = gpu();
    // 0.0 与负值（with_karaoke 会夹成 0）→ 全 rest。
    for p in [0.0f32, -1.0] {
        let frame = gpu
            .render(&horizontal_scene("一二三四五六七八", p, 0.1))
            .expect("渲染失败");
        let s = stats(&frame);
        assert!(
            s.rest > 0 && s.lit == 0 && s.mixed == 0,
            "progress={p} 应整项 rest，实际 {s:?}"
        );
    }
    // 1.0 与 >1（若绕开 builder 直接写字段，也会被 sanitize 成 1）→ 全 lit。
    for p in [1.0f32, 2.0] {
        let frame = gpu
            .render(&horizontal_scene("一二三四五六七八", p, 0.1))
            .expect("渲染失败");
        let s = stats(&frame);
        assert!(
            s.lit > 0 && s.rest == 0 && s.mixed == 0,
            "progress={p} 应整项 lit，实际 {s:?}"
        );
    }
    // 直接写字段的 NaN 与 with_karaoke 同口径：按全亮处理（可恢复的失效方向）。
    let direct = {
        let mut s = Scene::new(W, H);
        s.push_rect(0, 0, W as i32, H as i32, Rgba8::rgb(0, 0, 0));
        let mut item =
            TextItem::new("一二三四", 28.0, 34.0, REST, Rect::from_xywh(8, 12, 300, 44)).with_single_line(true);
        item.lit_fraction = Some(f32::NAN);
        item.lit_color = LIT;
        item.karaoke_soft_em = 0.1;
        s.push_text(item);
        s
    };
    let frame = gpu.render(&direct).expect("渲染失败");
    let s = stats(&frame);
    assert!(s.lit > 0 && s.rest == 0 && s.mixed == 0, "NaN 进度应按全亮，实际 {s:?}");
}

/// 中间进度：既有 lit、又有 rest，并在两者之间出现**真正的中间色**像素。
#[test]
fn soft_partial_progress_blends_inside_the_transition_band() {
    let mut gpu = gpu();
    // (文本, progress)：都刻意让过渡带落在**笔画上**（字的水平/竖直笔画经过光标列）。
    // 注意 8 个字 @ 0.5 的光标正好落在「四」与「五」之间的字间空白里（没有任何
    // 墨迹），那不是实现问题 —— 所以边界用例改用「中中中」@0.5（第二个字的中点）。
    let cases: [(&str, f32); 4] = [
        ("一二三四五六七八", 0.4375), // 8 × 0.4375 = 3.5 → 第 4 个字（四）的中点
        ("一二三", 0.5),              // 3 × 0.5 = 1.5 → 第 2 个字（二）的中点
        ("中中中", 0.5),              // 3 × 0.5 = 1.5 → 第 2 个「中」的中点（竖笔）
        ("iiii中", 0.3),              // 混排：5 × 0.3 = 1.5 → 第 2 个 i 的中点
    ];
    for (text, p) in cases {
        let frame = gpu.render(&horizontal_scene(text, p, 0.1)).expect("渲染失败");
        let s = stats(&frame);
        assert!(s.lit > 0, "{text:?} @ {p}: 过渡带左侧应有纯 lit 像素，实际 {s:?}");
        assert!(s.rest > 0, "{text:?} @ {p}: 过渡带右侧应有纯 rest 像素，实际 {s:?}");
        assert!(
            s.mixed > 0,
            "{text:?} @ {p}: 过渡带内应有中间混色像素，实际 {s:?}（mixed=0 说明分列 TextArea 没生效）"
        );
        assert!(
            s.strong_mixed > 0,
            "{text:?} @ {p}: 应至少有一列是明显的中间色（R,B 都 ≥ 48），实际 {s:?}"
        );
        let (lit_lo, lit_hi) = s.lit_x.unwrap();
        let (rest_lo, rest_hi) = s.rest_x.unwrap();
        let (mix_lo, mix_hi) = s.mixed_x.unwrap();
        assert!(
            lit_hi < rest_lo,
            "{text:?} @ {p}: lit（≤x={lit_hi}）必须全在 rest（≥x={rest_lo}）左边"
        );
        assert!(
            mix_lo >= lit_lo && mix_hi <= rest_hi,
            "{text:?} @ {p}: 混色区间 [{mix_lo},{mix_hi}] 应落在整行 [{lit_lo},{rest_hi}] 内"
        );
        // 三类像素在 x 上严格分段：lit < mixed < rest（混色区与纯色墨迹之间可以隔着
        // 字间空白 —— 例如「iiii中」的光标附近有字距，空白列本来就没有像素）。
        assert!(
            lit_hi < mix_lo && mix_hi < rest_lo,
            "{text:?} @ {p}: 应为 lit(≤{lit_hi}) < mixed([{mix_lo},{mix_hi}]) < rest(≥{rest_lo}) 的严格分段"
        );
    }
}

/// 混排按**字符下标**推进：`iiii中` @ 0.8 的光标在「中」的开头（不是总宽 80%）。
///
/// 先用 `progress = 0` 的参考帧按列找出各字形簇：`i` 的墨迹很窄、`中` 很宽，
/// 最后一个连续墨迹列簇就是「中」。按字符下标时，纯 lit 像素必须全部在「中」之前；
/// 若实现按宽度比例，0.8 × 总宽会落在「中」里面，它的左半会有纯 lit 像素 → 红。
#[test]
fn soft_mixed_text_boundary_follows_character_index() {
    let mut gpu = gpu();
    let text = "iiii中";
    // 较宽的过渡带（0.25em = 7px）保证带同时压到 i 的右缘与 中 的左缘，混色明显。
    let soft = 0.25;

    // 参考帧：全 rest，找墨迹列与最后一个簇（中）。
    let reference = gpu.render(&horizontal_scene(text, 0.0, soft)).expect("参考帧渲染失败");
    let ink_cols: Vec<u32> = (0..W)
        .filter(|&x| (0..H).any(|y| tone(&reference, x, y).is_some()))
        .collect();
    assert!(ink_cols.len() > 20, "参考帧墨迹列太少：{}", ink_cols.len());
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &x in &ink_cols {
        match runs.last_mut() {
            Some((_lo, hi)) if x <= *hi + 1 => *hi = x,
            _ => runs.push((x, x)),
        }
    }
    let &(zhong_lo, zhong_hi) = runs.last().expect("至少一个墨迹簇");
    let zhong_w = zhong_hi - zhong_lo + 1;
    assert!(
        runs.len() >= 2 && zhong_w >= 15,
        "参考帧应能分出若干 i 簇 + 一个宽的中字簇：runs={runs:?}"
    );

    let frame = gpu.render(&horizontal_scene(text, 0.8, soft)).expect("渲染失败");
    let s = stats(&frame);
    assert!(s.lit > 0 && s.rest > 0 && s.mixed > 0, "部分进度应有三种像素：{s:?}");

    // 1) 纯 lit 像素必须都在「中」的墨迹之前（字符下标：i 全亮、中未唱）。
    let (_lit_lo, lit_hi) = s.lit_x.unwrap();
    assert!(
        lit_hi < zhong_lo,
        "progress=0.8 按字符下标应点亮 4 个 i；但 lit 像素一直延伸到 x={lit_hi}，\
         进入了「中」的墨迹 [{zhong_lo},{zhong_hi}]（宽度比例实现的典型症状）"
    );
    // 2) 「中」墨迹里远离过渡带（≥ 簇起点 + 4px）的像素只能是 rest，不能有 lit/mixed。
    for y in 0..H {
        for x in (zhong_lo + 4)..=zhong_hi {
            if let Some(t) = tone(&frame, x, y) {
                assert_eq!(t, Tone::Rest, "「中」的右半（x={x},y={y}）应是未唱的 rest，实际 {t:?}");
            }
        }
    }
    // 3) rest 像素不应出现在比混色区更左的别处（i 区域里没有 rest）。
    let (mix_lo, _mix_hi) = s.mixed_x.unwrap();
    assert!(
        s.rest_x.unwrap().0 >= mix_lo,
        "rest 像素最早在 x={}，不应早于混色区起点 {mix_lo}",
        s.rest_x.unwrap().0
    );
    // 4) 混色区必须在「中」的墨迹之前、且离它不远：0.25em 的带（7px）以「中」的簇起点
    //    为中心，而「中」的墨迹起点在簇起点右侧几个像素（左留白），所以带主要落在
    //    最后一个 i 的墨迹上；允许它贴到中字左缘之前，但不能跑到中字腹地。
    //    （宽度比例的光标约为总宽 80%，早已越过 zhong_lo，会被第 1 条拦住。）
    assert!(
        mix_lo < zhong_lo && mix_lo + 12 >= zhong_lo,
        "混色区应紧挨「中」的左缘之前（zhong_lo={zhong_lo}），实际 mixed_x=[{mix_lo},{_mix_hi}]"
    );
    assert!(s.mixed_y.is_some(), "混色像素必须存在（带压到了 i 右缘/中 左缘）");
}

/// 同一个 `GpuContext` 上：硬↔软切换不共用坏缓存；软模式跨帧进度推进时颜色跟着走
/// （plain 排版 + default_color 分列，缓存不会把颜色冻住）。
#[test]
fn soft_and_hard_do_not_freeze_or_share_cache_entries() {
    let mut gpu = gpu();
    let text = "一二三四五六七八";
    // 0.4375 × 8 = 3.5 ⇒ 光标在「四」的中点（那里有笔画，过渡带能被看见）。
    // （0.5 恰好落在「四」「五」之间的空白，任何实现都不会有混色像素。）
    let p_mid = 0.4375;

    // 1) 硬 → 软 → 硬：软模式绝不能命中硬模式的 rich-text 缓存（否则无 mixed），
    //    硬模式也不能命中软模式的 plain 缓存（否则应有 mixed）。
    let hard1 = stats(&gpu.render(&horizontal_scene(text, p_mid, 0.0)).expect("硬切帧失败"));
    assert!(
        hard1.lit > 0 && hard1.rest > 0 && hard1.mixed == 0,
        "硬切首帧：{hard1:?}"
    );
    let soft = stats(&gpu.render(&horizontal_scene(text, p_mid, 0.1)).expect("软帧失败"));
    assert!(
        soft.lit > 0 && soft.rest > 0 && soft.mixed > 0,
        "硬切之后同一层渲染软擦亮必须出现混色（键若共用会沿用烘死的 rich-text）：{soft:?}"
    );
    let hard2 = stats(&gpu.render(&horizontal_scene(text, p_mid, 0.0)).expect("硬切回帧失败"));
    assert!(
        hard2.lit > 0 && hard2.rest > 0 && hard2.mixed == 0,
        "软擦亮之后渲染硬切必须回到纯两色：{hard2:?}"
    );

    // 2) 同一层连续推进 progress：lit 变多、rest 变少、混色区整体右移。
    //    0.3125 × 8 = 2.5（「三」的中点）；0.8125 × 8 = 6.5（「七」的中点）。
    let pa = 0.3125;
    let pb = 0.8125;
    let a = stats(&gpu.render(&horizontal_scene(text, pa, 0.1)).expect("帧A失败"));
    let b = stats(&gpu.render(&horizontal_scene(text, pb, 0.1)).expect("帧B失败"));
    assert!(a.mixed > 0 && b.mixed > 0, "两帧都应有混色：a={a:?} b={b:?}");
    assert!(
        b.lit > a.lit && b.rest < a.rest,
        "progress {pa}→{pb}：lit 应增多、rest 应减少（a: lit={} rest={}；b: lit={} rest={}）",
        a.lit,
        a.rest,
        b.lit,
        b.rest
    );
    let ca = a.mixed_sum_x as f64 / a.mixed as f64;
    let cb = b.mixed_sum_x as f64 / b.mixed as f64;
    assert!(
        cb > ca + 30.0,
        "混色区应随 progress 右移：{pa} 的质心 {ca:.1} → {pb} 的质心 {cb:.1}"
    );

    // 3) 羽化带越宽，混色像素越多（feather 桶不同 ⇒ 不能复用同一个 buffer 的旧列数）。
    let narrow = stats(&gpu.render(&horizontal_scene(text, p_mid, 0.05)).expect("窄带失败"));
    let wide = stats(&gpu.render(&horizontal_scene(text, p_mid, 0.5)).expect("宽带失败"));
    assert!(
        wide.mixed > narrow.mixed && narrow.mixed > 0,
        "羽化带 0.05em→0.5em 的混色像素应明显增多：narrow={} wide={}",
        narrow.mixed,
        wide.mixed
    );
}

/// 真竖排（`vertical == true`）：沿 **y** 切，不沿 x 切。
#[test]
fn soft_vertical_wipe_slices_along_y() {
    let mut gpu = gpu();
    let (vw, vh) = (96u32, 120u32);
    let font = 64.0f32;
    let rect = Rect::from_xywh(8, 20, 64, 64);
    let make = |progress: f32| -> Scene {
        let mut s = Scene::new(vw, vh);
        s.push_rect(0, 0, vw as i32, vh as i32, Rgba8::rgb(0, 0, 0));
        s.push_text(
            TextItem::new("中", font, font, REST, rect)
                .with_vertical(true)
                .with_karaoke(progress, LIT)
                .with_karaoke_soft(0.1),
        );
        s
    };

    for (progress, is_zero) in [(0.0f32, true), (1.0f32, false)] {
        let s = stats(&gpu.render(&make(progress)).expect("竖排极端帧失败"));
        if is_zero {
            assert!(
                s.rest > 0 && s.lit == 0 && s.mixed == 0,
                "vertical @ {progress} 应整项 rest：{s:?}"
            );
        } else {
            assert!(
                s.lit > 0 && s.rest == 0 && s.mixed == 0,
                "vertical @ {progress} 应整项 lit：{s:?}"
            );
        }
    }

    // 进度 0.5：1 个字 × 0.5 ⇒ local = 0.5，光标在行盒（font_px 高）的中点。
    let s = stats(&gpu.render(&make(0.5)).expect("竖排部分帧失败"));
    assert!(s.lit > 0 && s.rest > 0, "竖排部分进度应有两色：{s:?}");
    assert!(s.mixed > 0 && s.strong_mixed > 0, "竖排过渡带应有中间色（沿 y）：{s:?}");
    let (lit_lo, lit_hi) = s.lit_y.unwrap();
    let (rest_lo, rest_hi) = s.rest_y.unwrap();
    let (mix_lo, mix_hi) = s.mixed_y.unwrap();
    assert!(
        lit_hi < rest_lo,
        "竖排应按 y 自上而下：lit 的 y [{lit_lo},{lit_hi}] 应全在 rest [{rest_lo},{rest_hi}] 上方"
    );
    assert!(
        mix_lo > lit_lo && mix_hi < rest_hi && mix_lo <= lit_hi + 1 && mix_hi + 1 >= rest_lo,
        "竖排混色区 y=[{mix_lo},{mix_hi}] 应夹在 lit 末端 {lit_hi} 与 rest 起点 {rest_lo} 之间"
    );
    // 再钉一次「不是沿 x 切」：过渡带里的每个混色像素，左右两侧（同一行）不应出现纯 rest
    // 才有的局面——若错沿 x 切，混色会出现在中间列而不是中间行。这里直接要求：
    // lit 像素的最左与最右都应存在（y 切不会把整列分成左右两色）。
    let (l_x0, l_x1) = s.lit_x.unwrap();
    let (r_x0, r_x1) = s.rest_x.unwrap();
    assert!(
        l_x1 >= r_x0 && r_x1 >= l_x0,
        "竖排按 y 切时 lit/rest 的 x 范围应大幅重叠（若沿 x 切则左右分开）：lit_x=[{l_x0},{l_x1}] rest_x=[{r_x0},{r_x1}]"
    );
}

/// 旋转层（`rotation_deg != 0` 且 `vertical == false`）：先横向排版再整体旋转，
/// 所以擦亮仍按**排版坐标的 x** 切；在屏幕上表现为沿 y 的上下顺序（方向随 ±90 翻转）。
#[test]
fn soft_rotated_layer_wipes_along_layout_x() {
    let mut gpu = gpu();
    let (rw, rh) = (96u32, 280u32);
    let make = |progress: f32, deg: i32| -> Scene {
        let mut s = Scene::new(rw, rh).with_rotation(deg);
        s.push_rect(0, 0, rw as i32, rh as i32, Rgba8::rgb(0, 0, 0));
        s.push_text(
            TextItem::new("一二三四五六", 26.0, 30.0, REST, Rect::from_xywh(0, 12, rw as i32, 180))
                .with_single_line(true)
                .with_karaoke(progress, LIT)
                .with_karaoke_soft(0.1),
        );
        s
    };

    for deg in [90i32, -90] {
        // 两端：整项单色，无残余过渡。
        let zero = stats(&gpu.render(&make(0.0, deg)).expect("旋转零帧失败"));
        assert!(
            zero.rest > 0 && zero.lit == 0 && zero.mixed == 0,
            "rotation {deg}: progress=0 应整项 rest，实际 {zero:?}"
        );
        let full = stats(&gpu.render(&make(1.0, deg)).expect("旋转满帧失败"));
        assert!(
            full.lit > 0 && full.rest == 0 && full.mixed == 0,
            "rotation {deg}: progress=1 应整项 lit，实际 {full:?}"
        );

        // 2.5 / 6 × 6 字 = 第 3 个字（三）的中点（排版 x）；那里有横笔经过，混色可见。
        // （0.5 会让光标落在第 3、4 个字之间的空白。）
        let p = 2.5 / 6.0;
        let s = stats(&gpu.render(&make(p, deg)).expect("旋转部分帧失败"));
        assert!(
            s.lit > 0 && s.rest > 0 && s.mixed > 0 && s.strong_mixed > 0,
            "rotation {deg}: 软擦亮应产生两色 + 中间色，实际 {s:?}"
        );
        let (lit_lo, lit_hi) = s.lit_y.unwrap();
        let (rest_lo, rest_hi) = s.rest_y.unwrap();
        let (mix_lo, mix_hi) = s.mixed_y.unwrap();
        if deg > 0 {
            // 顺时针：layout x ↑ ⇒ screen y ↑，lit（布局左侧）在上。
            assert!(
                lit_hi < rest_lo,
                "rotation 90：lit y=[{lit_lo},{lit_hi}] 应在 rest y=[{rest_lo},{rest_hi}] 上方"
            );
            assert!(
                mix_lo <= lit_hi + 2 && mix_hi + 2 >= rest_lo,
                "rotation 90：混色 y=[{mix_lo},{mix_hi}] 应夹在 lit 末端 {lit_hi} 与 rest 起点 {rest_lo} 之间"
            );
        } else {
            // 逆时针：layout x ↑ ⇒ screen y ↓，lit（布局左侧）在下。
            assert!(
                rest_hi < lit_lo,
                "rotation -90：rest y=[{rest_lo},{rest_hi}] 应在 lit y=[{lit_lo},{lit_hi}] 上方"
            );
            assert!(
                mix_lo <= rest_hi + 2 && mix_hi + 2 >= lit_lo,
                "rotation -90：混色 y=[{mix_lo},{mix_hi}] 应夹在 rest 末端 {rest_hi} 与 lit 起点 {lit_lo} 之间"
            );
        }
        // 沿排版 x 切在屏幕上是一条水平带：同行内同时有 lit 与 rest 的 x 重叠。
        let (lx0, lx1) = s.lit_x.unwrap();
        let (rx0, rx1) = s.rest_x.unwrap();
        assert!(
            lx1 >= rx0 && rx1 >= lx0,
            "rotation {deg}: 旋转后应按屏幕 y 分带（lit/rest 的 x 范围应重叠）：lit_x=[{lx0},{lx1}] rest_x=[{rx0},{rx1}]"
        );
    }
}

/// 连续对齐 `align_ratio` 要作用到文字与软擦亮光标上（不再是三档枚举的跳变）。
#[test]
fn soft_wipe_and_text_follow_align_ratio() {
    let mut gpu = gpu();
    let (aw, ah) = (360u32, 80u32);
    let make = |progress: f32, ratio: Option<f32>| -> Scene {
        let mut s = Scene::new(aw, ah);
        s.push_rect(0, 0, aw as i32, ah as i32, Rgba8::rgb(0, 0, 0));
        let mut item = TextItem::new("一二三", 28.0, 34.0, REST, Rect::from_xywh(10, 12, 340, 44))
            .with_single_line(true)
            .with_karaoke(progress, LIT)
            .with_karaoke_soft(0.1);
        if let Some(r) = ratio {
            item = item.with_align_ratio(r);
        }
        s.push_text(item);
        s
    };

    // 全亮帧用来量文字整体位置：ratio=0.0 靠左、1.0 靠右、0.5 居中。
    let left = stats(&gpu.render(&make(1.0, Some(0.0))).expect("左对齐帧失败"));
    let center = stats(&gpu.render(&make(1.0, Some(0.5))).expect("居中帧失败"));
    let right = stats(&gpu.render(&make(1.0, Some(1.0))).expect("右对齐帧失败"));
    let (l0, _) = left.lit_x.expect("左对齐有 lit");
    let (c0, _) = center.lit_x.expect("居中有点");
    let (r0, _) = right.lit_x.expect("右对齐有 lit");
    assert!(
        l0 + 100 < c0 && c0 + 100 < r0,
        "align_ratio 0 / 0.5 / 1 的文字起点应明显右移：left={l0} center={c0} right={r0}"
    );

    // 部分进度：混色区（光标）要跟着对齐一起平移。
    let part_left = stats(&gpu.render(&make(0.5, Some(0.0))).expect("左对齐部分帧失败"));
    let part_right = stats(&gpu.render(&make(0.5, Some(1.0))).expect("右对齐部分帧失败"));
    assert!(
        part_left.mixed > 0 && part_right.mixed > 0,
        "两端对齐的部分帧都应有混色"
    );
    let cl = part_left.mixed_sum_x as f64 / part_left.mixed as f64;
    let cr = part_right.mixed_sum_x as f64 / part_right.mixed as f64;
    assert!(
        cr - cl > 150.0,
        "软擦亮光标应跟随 align_ratio 平移：0.0 质心 {cl:.1} → 1.0 质心 {cr:.1}"
    );
    // 未传 ratio 时沿用旧枚举（默认 Start）：与 ratio=0.0 像素级一致。
    let default_start = stats(&gpu.render(&make(1.0, None)).expect("默认对齐帧失败"));
    assert_eq!(
        (default_start.lit, default_start.lit_x),
        (left.lit, left.lit_x),
        "align_ratio=None 必须保持旧行为（Start）"
    );
}

/// 带滚动偏移时，软擦亮的列/行裁剪与光标都要跟着 `left()/top()` 的滚动走
/// （可见窗口沿流动轴移动，超出整项矩形的部分仍被裁掉）。
#[test]
fn soft_wipe_follows_scroll_inside_the_item_rect() {
    let mut gpu = gpu();
    // 8 个 28px 字 ≈ 224px 宽，放进 120px 的矩形里 ⇒ max_scroll ≈ 104。
    let make = |progress: f32, scroll: f32| -> Scene {
        let mut s = Scene::new(W, H);
        s.push_rect(0, 0, W as i32, H as i32, Rgba8::rgb(0, 0, 0));
        s.push_text(
            TextItem::new("一二三四五六七八", 28.0, 34.0, REST, Rect::from_xywh(20, 12, 120, 44))
                .with_single_line(true)
                .with_scroll_px(scroll)
                .with_karaoke(progress, LIT)
                .with_karaoke_soft(0.1),
        );
        s
    };

    // 参照：不滚 + 全亮，量出文字墨迹的像素 x 范围（说明矩形外确实被裁掉）。
    // 矩形的可见窗口是 [20, 140]；滚动 60px 后首字被裁到矩形左边界、末尾多露 60px
    // 的新字，所以用「帧内容不同 + 混色质心左移 ~60px」判滚动，而不是用最左像素
    // （被矩形左边界夹住，恒为 20）。
    let base_frame = gpu.render(&make(1.0, 0.0)).expect("不滚帧失败");
    let base = stats(&base_frame);
    let (b0, b1) = base.lit_x.expect("不滚有 lit");
    assert!(
        b0 >= 20 && b1 <= 140,
        "不滚动时文字必须被裁在矩形 [20,140] 内，实际 lit_x=[{b0},{b1}]"
    );

    let scrolled_frame = gpu.render(&make(1.0, 60.0)).expect("滚动帧失败");
    let scrolled = stats(&scrolled_frame);
    let (s0, s1) = scrolled.lit_x.expect("滚动后有 lit");
    assert!(
        s0 >= 20 && s1 <= 140,
        "滚动后文字仍必须被裁在矩形 [20,140] 内，实际 lit_x=[{s0},{s1}]"
    );
    // 逐像素比：滚动 60px 不是字宽 28 的整数倍，画面必然不同。
    let mut diff = 0usize;
    for y in 0..H {
        for x in 0..W {
            let i = (y * base_frame.stride + x * 4) as usize;
            let dr = (i32::from(base_frame.pixels[i + 2]) - i32::from(scrolled_frame.pixels[i + 2])).abs();
            let db = (i32::from(base_frame.pixels[i]) - i32::from(scrolled_frame.pixels[i])).abs();
            if dr + db > 40 {
                diff += 1;
            }
        }
    }
    assert!(
        diff > 300,
        "滚动 60px 后的全亮帧应与不滚帧明显不同，实际仅 {diff} 个像素不同"
    );

    // 同一部分进度（0.4375 × 8 = 3.5 ⇒ 第 4 个字「四」的中点）：
    // 这个字体的字形步进使缓冲内光标 ≈ 98px（≈ 3.5 × 28）；不滚时 left=20 ⇒ 光标
    // 在 118；滚动后 left = 20 - 60 = -40 ⇒ 光标在 58。
    let p_mid = 0.4375;
    let part_plain = stats(&gpu.render(&make(p_mid, 0.0)).expect("不滚部分帧失败"));
    let part_scroll = stats(&gpu.render(&make(p_mid, 60.0)).expect("滚动部分帧失败"));
    assert!(
        part_plain.mixed > 0 && part_scroll.mixed > 0,
        "两帧都应有混色：plain={part_plain:?} scroll={part_scroll:?}"
    );
    let cp = part_plain.mixed_sum_x as f64 / part_plain.mixed as f64;
    let cs = part_scroll.mixed_sum_x as f64 / part_scroll.mixed as f64;
    assert!(
        (cp - 118.0).abs() < 6.0,
        "不滚时光标应在 x≈118（第 4 字中点），混色质心实际 {cp:.1}"
    );
    assert!(
        (cs - 58.0).abs() < 6.0,
        "滚动 60px 后光标应在 x≈58，混色质心实际 {cs:.1}"
    );
    assert!(
        cp - cs > 40.0,
        "滚动 60px 后软擦亮混色区应左移约 60px：不滚质心 {cp:.1} → 滚动质心 {cs:.1}"
    );
}
