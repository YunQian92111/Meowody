// SPDX-License-Identifier: GPL-3.0-only
//! v0.4 竖排混排的**产品路径**端到端验证（走真 GPU）。
//!
//! # 与 `vertical_mixed.rs` 的分工
//!
//! `vertical_mixed.rs` 是 **spike**：它在测试文件内部实现了一份切段与纵向修正的
//! 原型，用来在动产品代码之前先证明「这个效果做得出来」。它**不验证**产品代码
//! 用的是同一套规则。
//!
//! 本文件验证的是**产品路径**：
//! - 切段用 `meowody_render::split_segments`（`src/vertical.rs` 里的那一份）
//! - 产出两层 `TextItem`（`vertical == true` 与 `== false` 混在同一帧）
//! - 交给真的 `GpuContext::render_into`，由 `text_upright` / `text_rot` 两层分别绘制
//!
//! # 这条测试守的核心风险
//!
//! `gpu.rs` 原来是**全帧二选一**：`should_rotate_text` 返回真就整帧文字都进
//! 中间纹理再转 90°。v0.4 把它拆成两层之后，「同一帧里一半转、一半不转」
//! 才第一次成为可能。这条测试是那个拆分的唯一验收 —— 少了它，
//! 拆分只是「编译通过」，出问题要等真机截图才发现。
//!
//! # 判定方式
//!
//! 48×480 的竖排画布上放「我」+ 一段英文。若两层都对：
//! - 中文那格在 `x ∈ [5, 23)`（交叉轴槽内）有墨迹
//! - 英文那段的墨迹**在这个槽内沿 y 连续排开 ≥ 2 个字符宽**（说明它是躺着的
//!   一段，而不是被拆成一格一个字母）
//!
//! 若旋转层没生效（那一层没画），英文那段的墨迹会整个消失 —— 第一断言就能抓到。

use meowody_core::Rect;
use meowody_render::{GpuContext, Rgba8, Scene, TextItem};

/// 画布：竖排任务栏 48×480（v0.4 长边）。
const W: u32 = 48;
const H: u32 = 480;
/// 字号与字格（`LYRIC_CUR_EPX == LYRIC_CUR_CROSS_EPX == 18`）。
const FONT: f32 = 18.0;
/// 交叉轴槽：`(48 − 18) / 2 = 15`? 不 —— v0.4 的边距是 5，带宽 18，
/// 所以当前行落在 `x ∈ [5, 23)`（左右各留 5，中间 18，右边 20 给第二行? 不，
/// 第二行是与第一行**同列**的两段，见 §2.1：交叉轴 48 = 5 + 18 + 5 + 16 + 4? ）。
///
/// 实际值是 `LYRIC_CROSS_MARGIN_EPX = 5`、当前行 18、间距 4、下一行 16：
/// `5 + 18 + 4 + 16 + 5 = 48`。所以当前行带宽 `x ∈ [5, 23)`。
const BAND_X: i32 = 5;
const CELL: i32 = 18;
/// 歌词槽起点（避开封面圆盘 48 与频谱 96：`48 + 2 + 96 + 2 = 148`）。
const SLOT_Y: i32 = 148;
const SLOT_H: i32 = 332;

fn alpha_at(f: &meowody_render::Frame, x: u32, y: u32) -> u8 {
    f.pixels[(y * f.stride + x * 4 + 3) as usize]
}

/// 在 `y ∈ [y0, y1)` 的区间内，`x ∈ [x0, x1)` 的列上是否有亮像素。
fn has_ink(f: &meowody_render::Frame, x0: i32, x1: i32, y0: i32, y1: i32) -> bool {
    for y in y0.max(0) as u32..(y1.min(f.height as i32)).max(0) as u32 {
        for x in x0.max(0) as u32..(x1.min(f.width as i32)).max(0) as u32 {
            if alpha_at(f, x, y) > 40 {
                return true;
            }
        }
    }
    false
}

/// 逐行统计槽内墨迹像素数（用于判「连续排开」）。
fn ink_rows_in_band(f: &meowody_render::Frame) -> Vec<usize> {
    let lo = BAND_X as u32;
    let hi = (BAND_X + CELL) as u32;
    let mut rows = vec![0usize; f.height as usize];
    for (y, n) in rows.iter_mut().enumerate() {
        for x in lo..hi {
            if alpha_at(f, x, y as u32) > 40 {
                *n += 1;
            }
        }
    }
    rows
}

fn gpu() -> GpuContext {
    GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）")
}

/// 按 `build_lyrics` 的同一套规则产出一帧「竖排混排」场景。
///
/// # 为什么在测试里重写一遍而不是直接调 `push_vertical_mixed`
///
/// `push_vertical_mixed` 在 `meowody-app` 里是私有函数，而 `meowody-render` 的
/// 集成测试不能依赖 `meowody-app`（会把 `windows` 依赖拖进来，违反 AC-NF7.6）。
/// 所以这里用**同一批公开 API**（`split_segments` / `vert_form` / `punct_dy` /
/// `clip_to_slot`）复现那 20 行逻辑。
///
/// 这意味着本文件**不**验证 `push_vertical_mixed` 自己（那由 `meowody-app` 的
/// 单元测试覆盖），它验证的是「这样产出两层文字，GPU 端确实各画各的」——
/// 也就是 `text_upright` / `text_rot` 的拆分本身。
fn mixed_scene(text: &str) -> Scene {
    let slot = Rect::from_xywh(BAND_X, SLOT_Y, CELL, SLOT_H);
    let mut scene = Scene::new(W, H).with_rotation(90);
    // 背景：alpha=1 的命中底板（与产品一致，缺了它竖排画布会全透明，像素断言
    // 会被「透明底 = 0 亮」掩盖掉真实问题）。
    scene.push_rect(0, 0, W as i32, H as i32, Rgba8::rgba(0, 0, 0, 1));

    let mut cursor = slot.y as f32;
    for seg in meowody_render::split_segments(text) {
        match seg {
            meowody_render::Segment::Upright(ch) => {
                let shown = meowody_render::vert_form(ch);
                let dy = if meowody_render::vertical::needs_dy(ch) {
                    meowody_render::vertical::punct_dy(FONT)
                } else {
                    0
                };
                if let Some(r) = meowody_render::vertical::clip_to_slot(slot, cursor, FONT) {
                    let r = Rect::from_xywh(r.x, r.y + dy, r.w, (r.h - dy).max(1));
                    scene.push_text(
                        TextItem::new(shown.to_string(), FONT, FONT, Rgba8::rgba(255, 255, 255, 255), r)
                            .with_vertical(true),
                    );
                }
                cursor += FONT;
            }
            meowody_render::Segment::Rotated(run) => {
                let len = meowody_render::vertical::measure_run_px(&run, FONT).max(FONT);
                if let Some(r) = meowody_render::vertical::clip_to_slot(slot, cursor, len) {
                    scene.push_text(
                        TextItem::new(run, FONT, FONT, Rgba8::rgba(255, 255, 255, 255), r).with_single_line(true),
                    );
                }
                cursor += len;
            }
        }
    }
    scene
}

/// **核心验收**：同一帧里中文直立、英文字母躺下，两者都真的画出来了。
#[test]
fn upright_and_rotated_layers_both_render_in_one_frame() {
    let mut gpu = gpu();
    let scene = mixed_scene("我love你");
    let frame = gpu.render(&scene).expect("渲染失败");

    // 中文格：「我」占 (5..23, 148..166)。必须有墨迹。
    assert!(
        has_ink(&frame, BAND_X, BAND_X + CELL, SLOT_Y, SLOT_Y + CELL),
        "第一格（中文「我」）没有任何墨迹 —— 直立层没画出来"
    );

    // 英文段紧跟在第一格之后，长度至少 2 个字符宽。
    let run_y0 = SLOT_Y + CELL;
    assert!(
        has_ink(&frame, BAND_X, BAND_X + CELL, run_y0, run_y0 + CELL * 2),
        "英文段两格高范围内没有墨迹 —— 旋转层没画出来（`text_rot` 没生效）"
    );

    // 再往后一格里是「你」，也该有墨迹（证明英文段结束后直立层继续）。
    let third_y = run_y0 + 30; // 英文 "love" 约 3 格宽，取一个稳妥的起点
    assert!(
        has_ink(&frame, BAND_X, BAND_X + CELL, third_y, third_y + SLOT_H),
        "英文段之后应还有「你」，但后半段整块空白"
    );
}

/// 英文段必须是**躺下的一整段**，不能被拆成一格一个字母。
///
/// # 判据：墨迹沿 y 连续
///
/// - 躺下的一整段：一个字母紧挨一个字母沿 y 排开，纵向墨迹**几乎不中断**。
/// - 拆成一格一个字母（用户 m03299 否掉的形态）：每个字母占一格 18 px，
///   `love` 四格会拉成 72 px，且格与格之间有明显空隙。
///
/// 用「墨迹行数占整段长度的比例」区分：躺下的段落 ≥ 70%，拆散的 < 50%。
#[test]
fn latin_run_is_contiguous_not_per_letter() {
    let mut gpu = gpu();
    let scene = mixed_scene("love");
    let frame = gpu.render(&scene).expect("渲染失败");

    let rows = ink_rows_in_band(&frame);
    let span = meowody_render::vertical::measure_run_px("love", FONT).max(FONT);
    let y0 = SLOT_Y as usize;
    let y1 = (SLOT_Y as f32 + span).ceil() as usize;
    let lit = rows[y0..y1.min(rows.len())].iter().filter(|n| **n > 0).count();
    let total = y1 - y0;

    assert!(
        lit as f32 / total as f32 >= 0.70,
        "英文段墨迹只覆盖 {lit}/{total} 行（{:.0}%）—— 字母之间有空隙，\
         说明被拆成了一格一个字母（用户 m03299 明确否掉的形态）",
        lit as f32 / total as f32 * 100.0
    );
    // 且总长度必须**远小于**「一格一个字母」的 4×18 = 72 px
    assert!(
        span < 72.0,
        "英文段占 {span} px，接近 4 个独立字格（72）—— 没有被当作一整段横排"
    );
}

/// 纯中文歌词不得产出任何旋转层内容（不白跑中间纹理 + blit）。
///
/// # 为什么这条重要
///
/// `should_rotate_text` 若写成「只要 `rotation_deg != 0` 就转」，中文歌每帧都会
/// 多一次中间纹理创建 + 一次全屏 blit（实测 0.3 ms/帧，20 Hz 下 0.6% 单核）。
/// 这个代价在功能上看不出来，只能靠这条测试钉住。
#[test]
fn pure_chinese_scene_has_no_rotated_items() {
    let scene = mixed_scene("我很好");
    let rotated: Vec<&TextItem> = scene.texts.iter().filter(|t| !t.vertical).collect();
    assert!(
        rotated.is_empty(),
        "纯中文场景不该有旋转层项，实际有 {} 个：{:?}",
        rotated.len(),
        rotated.iter().map(|t| &t.text).collect::<Vec<_>>()
    );
    // 竖排下这些项仍在「直立层」里，而且 `should_rotate_text` 按项的 `vertical`
    // 判定，所以整帧不会走旋转路径。
    assert_eq!(scene.texts.len(), 3, "三个字应产出三个直立项");
}

/// 标点那格换形并下移后，墨迹仍在本格内、不跨到上一格。
///
/// # 这条是 §3.6.3 的像素级判据（对应 spike 的 `punct_dy_*`）
///
/// v0.3 的失败形态是：`U+FE12` 的墨迹**跨格**（上半截落在上一格里）。
/// 换成 `U+FE12` 但不下移时，墨迹落在本格 `y 0..2`，看起来像「句号贴在字顶」；
/// 而下移量过大会把它推到下一格。
#[test]
fn punct_ink_stays_inside_its_own_cell() {
    let mut gpu = gpu();
    let scene = mixed_scene("好。");
    let frame = gpu.render(&scene).expect("渲染失败");

    // 第一格「好」、第二格「。」（下移了 punct_dy）
    let cell_y0 = (SLOT_Y + CELL) as u32;
    let cell_y1 = (SLOT_Y + CELL * 2) as u32;
    let mut inside = 0usize;
    for y in cell_y0..cell_y1 {
        for x in BAND_X as u32..(BAND_X + CELL) as u32 {
            if alpha_at(&frame, x, y) > 40 {
                inside += 1;
            }
        }
    }
    assert!(inside > 0, "句号那格完全没有墨迹 —— 换形或下移把它弄丢了");

    // 上一格的下半部（「好」的下半截）里不该有句号的墨迹叠加痕迹。
    // 判据取「句号所在列宽内的亮像素集中在格内中上部」——
    // 直接断言「墨迹中心在本格内」更稳。
    let mut sum_y = 0f64;
    let mut n = 0f64;
    for y in cell_y0..cell_y1 {
        for x in BAND_X as u32..(BAND_X + CELL) as u32 {
            if alpha_at(&frame, x, y) > 40 {
                sum_y += y as f64;
                n += 1.0;
            }
        }
    }
    let center = sum_y / n;
    let lo = cell_y0 as f64 + 1.0;
    let hi = cell_y1 as f64 - 1.0;
    assert!(
        center > lo && center < hi,
        "句号墨迹中心 {center:.1} 落在本格 [{cell_y0}, {cell_y1}) 之外 —— 跨格了"
    );
}

/// **B2' 验收**：旋转段（整段躺下的英文）在槽底被渐隐，顶端不受污染。
///
/// 一个 `TextItem` 只有单个 `color.a`，整段一个 item 时「段尾淡出」物理上
/// 无法表达 —— 渐隐改由旋转层**片元着色器**按屏幕 y 逐像素做（`gpu/shader.rs`
/// 的 `ROTATE_BLIT`）。这条测试是那条着色器路径的**唯一**验收：
/// 只测 `edge_fade_alpha`（`vertical.rs` 的单测）或只测 app 侧接线
/// （`session.rs` 的 `rotated_run_sets_scene_edge_fade`）都覆盖不到
/// 「像素真的淡了」这一环。
///
/// # 判据
///
/// 同一场景渲染两次：一次开渐隐、一次关（`band=0`）。开渐隐时，槽底
/// 24 px 带内的**平均** alpha 必须显著低于带上方同列；关掉时两者必须接近。
/// 用「开 vs 关」的差来判，而不是单看一个绝对阈值 —— 字体覆盖率的随机性
/// 会让单帧绝对值抖动，但差值只由渐隐产生。
///
/// # 证伪
///
/// 把 `gpu/shader.rs` 里 `c = c * k` 删掉 ⇒ 开/关两次渲染的底端平均 alpha
/// 相同，本测试红。
#[test]
fn rotated_run_fades_out_at_slot_tail() {
    let slot = Rect::from_xywh(BAND_X, SLOT_Y, CELL, SLOT_H);
    // 一段长英文：整段一个 `TextItem`（非 vertical）⇒ 走旋转层。
    //
    // 2026-12-15 正文换等线（DengXian）后，英文推进比雅黑窄约 11%
    // （`hello world … slot` 在 18px 下 455px vs 512px）。原串刚好铺过槽位
    // （332px），换字体后槽尾 y=430..480 的墨迹密度掉到平均值 34.3，触不到
    // 「带上方必须有墨迹 > 40」的前提阈值。加长到两倍槽长，让两种字体都
    // 确定铺满槽底 —— 本测试守的是「渐隐带对旋转段生效」，不是宽度。
    let run = "hello world this is a long english line that overflows the slot";

    let render = |band: f32| {
        let mut gpu = gpu();
        let mut scene = Scene::new(W, H).with_rotation(90);
        scene.push_rect(0, 0, W as i32, H as i32, Rgba8::rgba(0, 0, 0, 1));
        scene.push_text(TextItem::new(run, FONT, FONT, Rgba8::rgba(255, 255, 255, 255), slot).with_single_line(true));
        let scene = scene.with_rot_edge_fade(band, Some((BAND_X, BAND_X + CELL)));
        gpu.render(&scene).expect("渲染失败")
    };

    let f_on = render(24.0);
    let f_off = render(0.0);

    // 列范围 = 当前行槽的交叉轴。
    let (x0, x1) = (BAND_X as u32, (BAND_X + CELL) as u32);
    // 带上方：槽内靠上、远离渐隐带的一段。
    let upper = ((SLOT_Y + 40) as u32, (SLOT_Y + 60) as u32);
    // 深带：槽尾 24 px 里最靠下的 10 px（y=470..480，k 从 0.417 降到 0.042）。
    let deep = (H - 10, H);

    let avg = |f: &meowody_render::Frame, y0: u32, y1: u32| -> f64 {
        let mut sum = 0f64;
        let mut n = 0f64;
        for y in y0..y1 {
            for x in x0..x1 {
                sum += alpha_at(f, x, y) as f64;
                n += 1.0;
            }
        }
        sum / n
    };

    let on_upper = avg(&f_on, upper.0, upper.1);
    let on_deep = avg(&f_on, deep.0, deep.1);
    let off_upper = avg(&f_off, upper.0, upper.1);
    let off_deep = avg(&f_off, deep.0, deep.1);

    // 前提：关掉渐隐时，带上方与带内都该有墨迹（否则量到的是空白）。
    //
    // 阈值 20 是按正文等线（DengXian）标定的：等线比雅黑细，这段行的
    // 平均 alpha 实测 34.3（雅黑 > 40）；空白背景是 1，20 足以区分「有墨」
    // 与「空白」。不要调回 40 —— 那会把正常的等线渲染误判成空白。
    assert!(
        off_upper > 20.0,
        "前提：带上方必须有墨迹，实际平均 alpha {off_upper:.1}"
    );
    assert!(
        off_deep > 10.0,
        "前提：带内必须有墨迹（文字确实铺到槽底），实际平均 alpha {off_deep:.1}"
    );
    // 关掉渐隐时，带内与带上方应当接近（差只来自字体覆盖率）。
    assert!(
        (off_deep - off_upper).abs() < 30.0,
        "关掉渐隐时带内/带上方不该有系统差异：upper={off_upper:.1} deep={off_deep:.1}"
    );
    // 开着渐隐：带内必须被显著压低。
    assert!(
        on_deep < off_deep * 0.6,
        "渐隐没作用到旋转段：开={on_deep:.1} 关={off_deep:.1}（应显著更低）"
    );
    // 渐隐只该影响带内：带上方开/关应当一致。
    assert!(
        (on_upper - off_upper).abs() < 15.0,
        "渐隐污染了带上方：开={on_upper:.1} 关={off_upper:.1}"
    );
}

/// **v1.5 真机缺陷的像素级回归**：顶格只露下半截时，必须真的从槽顶之上起画、
/// 由 `clip_rect` 裁出槽内那 8 px（字的**下半截**），而不是把排版原点钉在槽顶
/// 画成「字的上半截」。
///
/// 真机症状：竖排长句滚动时第一个字不跟着滚，后面的字向上盖在它上面
/// （用户截图里两个字叠在一起）。根因是 `clip_to_slot` 的交集被直接当成了
/// 排版矩形 ⇒ 顶格 `rect.y` 被钉在 `slot.y`。修法：排版矩形 `rect` 跟着游标
/// （`y = slot.y - 10`），可见窗交给 `TextItem::clip_rect`（`TextBounds`）。
///
/// # 判据（三帧对比）
///
/// - A 正确形态：`rect.y = SLOT_Y - 10`、`clip_rect = [SLOT_Y, SLOT_Y + 8)`；
/// - B 参照：同一 `rect.y = SLOT_Y - 10`、不裁剪 ⇒ 槽顶下方 8 px 带里自然就是
///   该字的下半截。A 的这条带必须与 B **逐像素一致**（裁剪只切掉槽外部分，不挪字）；
/// - C 旧缺陷形态：`rect.y = SLOT_Y`、高只有 8 ⇒ 画出来的是字的上半截。
///   A 必须与 C 明显不同，否则说明字根本没从槽顶之上起画。
#[test]
fn top_partial_cell_is_clipped_not_pinned_to_slot_top() {
    let full = Rect::from_xywh(BAND_X, SLOT_Y - 10, CELL, CELL);
    let clip = Rect::from_xywh(BAND_X, SLOT_Y, CELL, CELL - 10);
    let render = |rect: Rect, clip_rect: Option<Rect>| -> meowody_render::Frame {
        let mut gpu = gpu();
        let mut scene = Scene::new(W, H).with_rotation(90);
        scene.push_rect(0, 0, W as i32, H as i32, Rgba8::rgba(0, 0, 0, 1));
        let mut item =
            TextItem::new("我".to_string(), FONT, FONT, Rgba8::rgba(255, 255, 255, 255), rect).with_vertical(true);
        if let Some(c) = clip_rect {
            item = item.with_clip_rect(c);
        }
        scene.push_text(item);
        gpu.render(&scene).expect("渲染失败")
    };

    let correct = render(full, Some(clip));
    let unclipped = render(full, None);
    let old_bug = render(clip, Some(clip));

    let band = |f: &meowody_render::Frame| -> Vec<u8> {
        let mut out = Vec::new();
        for y in SLOT_Y as u32..(SLOT_Y + CELL - 10) as u32 {
            for x in BAND_X as u32..(BAND_X + CELL) as u32 {
                out.push(alpha_at(f, x, y));
            }
        }
        out
    };
    let a = band(&correct);
    let b = band(&unclipped);
    let c = band(&old_bug);

    assert!(
        a.iter().any(|&v| v > 40),
        "前提：顶格可见带内必须真的有墨迹（「我」的下半截）"
    );
    assert_eq!(
        a, b,
        "A(裁剪) 与 B(不裁剪) 在槽内可见带里必须逐像素一致——裁剪只能切像素，不能挪字"
    );
    let diff_ac = a
        .iter()
        .zip(c.iter())
        .filter(|(x, y)| (**x as i32 - **y as i32).abs() > 30)
        .count();
    assert!(
        diff_ac > 8,
        "A 必须与旧的「钉在槽顶」形态明显不同（差异像素只有 {diff_ac}）"
    );
    // 槽顶之上不得有墨迹（clip 生效）；不裁剪的参照帧在同一区域必须有墨迹（字确实从槽顶之上起画）。
    let has_ink_above = |f: &meowody_render::Frame| -> bool {
        (0..SLOT_Y as u32).any(|y| (BAND_X as u32..(BAND_X + CELL) as u32).any(|x| alpha_at(f, x, y) > 40))
    };
    assert!(!has_ink_above(&correct), "裁剪窗在槽顶，槽顶之上不该有任何墨迹");
    assert!(
        has_ink_above(&unclipped),
        "前提：不裁剪时字的上半截必须画在槽顶之上（排版原点 = SLOT_Y - 10）"
    );
}
