// SPDX-License-Identifier: GPL-3.0-only
//! 圆角柱几何原语的验收（UI 美化方案 P0-4 / 工作流 B）。
//!
//! # 这里守的是什么
//!
//! 频谱要从「纯白方角块」变成「胶囊柱」，靠的是 CPU 侧三角化 ——
//! **不改着色器、不加顶点属性、不上 MSAA**。所以几何正确性只能在这里钉：
//!
//! 1. 半径退化时必须与 `push_rect` **逐顶点一致**（否则等于白改了既有路径）；
//! 2. 半径再大也**不许把顶点推出矩形**（频谱区固定 96 Epx，外凸会吃掉
//!    封面与频谱之间那 2 Epx 的缝 —— 这是验收硬项）；
//! 3. 柱只圆**自由端**，靠基线那端必须保持直角（圆了会像没贴住边）。

use meowody_core::Rect;
use meowody_render::{BarEnd, GpuContext, Rgba8, Scene};

const W: u32 = 96;
const H: u32 = 480;

fn scene() -> Scene {
    Scene::new(W, H)
}

const SOLID: Rgba8 = Rgba8::rgba(245, 213, 222, 255);

/// NDC → 像素坐标（`to_ndc` 的逆运算，测试专用）。
fn px(ndc: [f32; 2]) -> (f32, f32) {
    ((ndc[0] + 1.0) / 2.0 * W as f32, (1.0 - ndc[1]) / 2.0 * H as f32)
}

/// 顶点数。
fn n(s: &Scene) -> usize {
    s.vertices.len()
}

/// **r ≤ 1 必须完全退化成 `push_rect`**：顶点数与坐标都逐位相同。
///
/// 证伪：把 `push_round_rect` 里 `r <= 1` 的早退改成 `r <= 0` ⇒ 红
/// （r=1 会走三角化，顶点数从 6 变成几十个）。
#[test]
fn tiny_radius_is_bitwise_identical_to_rect() {
    for r in [0, 1, -5] {
        let mut a = scene();
        a.push_rect(10, 20, 4, 20, SOLID);
        let mut b = scene();
        b.push_round_rect(Rect::from_xywh(10, 20, 4, 20), r, SOLID);
        assert_eq!(n(&a), 6, "前提：push_rect 发 6 个顶点");
        assert_eq!(n(&b), n(&a), "r={r} 应退化成 push_rect，实际顶点 {}", n(&b));
        for (i, (va, vb)) in a.vertices.iter().zip(b.vertices.iter()).enumerate() {
            assert_eq!(va.ndc, vb.ndc, "r={r} 第 {i} 个顶点坐标不一致");
        }
    }
}

/// **半径必须夹到 `min(w,h)/2`，且任何顶点都不许越出矩形**。
///
/// 这是「圆角吃掉那 2 Epx 缝」的钉子：柱宽 4、半径传 100，
/// 若不夹取，弧心会跑到矩形外、顶点凸出去。
///
/// 证伪：把 `clamp_radius` 的 `min(w.min(h)/2)` 去掉 ⇒ 红。
#[test]
fn radius_clamps_and_never_escapes_the_box() {
    let cases = [
        (10i32, 20i32, 4i32, 20i32, 100i32), // 半径远超短边
        (10, 20, 4, 20, 2),                  // 正好等于短边一半
        (30, 40, 20, 6, 9),                  // 长条形，高度是短板
        (0, 0, 480, 48, 24),                 // 横排大矩形
        (5, 5, 3, 3, 3),                     // 比像素还小的圆角
    ];
    for (x, y, w, h, r) in cases {
        let mut s = scene();
        s.push_round_rect(Rect::from_xywh(x, y, w, h), r, SOLID);
        assert!(n(&s) > 0, "矩形 {w}x{h} 不该画空");
        let (bx0, by0) = (x as f32, y as f32);
        let (bx1, by1) = ((x + w) as f32, (y + h) as f32);
        for (i, v) in s.vertices.iter().enumerate() {
            let (px0, py0) = px(v.ndc);
            assert!(
                px0 >= bx0 - 0.001 && px0 <= bx1 + 0.001 && py0 >= by0 - 0.001 && py0 <= by1 + 0.001,
                "r={r} 矩形 {w}x{h} 第 {i} 个顶点落在 ({px0:.2},{py0:.2})，越出 [{bx0}..{bx1}]x[{by0}..{by1}]"
            );
        }
    }
}

/// 圆角柱**只圆自由端**：靠基线那端的顶点必须正好落在矩形底边的两个角上。
///
/// 证伪：把 `push_bar_rounded` 的 `[true,true,false,false]` 改成
/// `[true,true,true,true]` ⇒ 红（底边角点被弧点取代，缩进去了）。
#[test]
fn bar_rounds_only_the_free_end() {
    let mut s = scene();
    // 柱占满高度（level=1），底边在 y=100+40=140
    // level=1.0 ⇒ 柱占满矩形，直接走 at 版（顶端圆）
    s.push_bar_rounded_at(Rect::from_xywh(10, 100, 4, 40), SOLID, 2, BarEnd::Top);

    let bottom = 140.0f32;
    let left = 10.0f32;
    let right = 14.0f32;
    let at = |want_x: f32| {
        s.vertices
            .iter()
            .any(|v| (px(v.ndc).0 - want_x).abs() < 0.001 && (px(v.ndc).1 - bottom).abs() < 0.001)
    };
    assert!(at(left), "基线左角 (10,140) 必须存在（直角）—— 缺失说明底边被圆了");
    assert!(at(right), "基线右角 (14,140) 必须存在（直角）—— 缺失说明底边被圆了");

    // 反向确认：底边上不该出现「内缩」的弧点（x 严格在 10..14 之间）
    let inset = s
        .vertices
        .iter()
        .filter(|v| {
            let (x, y) = px(v.ndc);
            (y - bottom).abs() < 0.001 && x > left + 0.001 && x < right - 0.001
        })
        .count();
    assert_eq!(inset, 0, "底边出现 {inset} 个内缩弧点 ⇒ 基线端被圆了，柱会像没贴住边");
}

/// 圆角柱同样**不许越出柱的矩形**（level 决定实际高度）。
///
/// 证伪：把弧点算成 `center + rf` 改成 `center + rf + 1.0` ⇒ 红。
#[test]
fn rounded_bar_stays_within_its_filled_height() {
    for level in [0.2f32, 0.5, 0.8, 1.0] {
        let mut s = scene();
        let (bx, by, bw, bh) = (20i32, 100i32, 4i32, 40i32);
        let filled = ((bh as f32) * level).round().max(1.0) as i32;
        // 复刻 push_bar 的生长语义：靠底边、向上长，顶端圆。
        s.push_bar_rounded_at(Rect::from_xywh(bx, by + bh - filled, bw, filled), SOLID, 2, BarEnd::Top);
        let top = (by + bh - filled) as f32;
        for (i, v) in s.vertices.iter().enumerate() {
            let (x, y) = px(v.ndc);
            assert!(
                x >= bx as f32 - 0.001 && x <= (bx + bw) as f32 + 0.001,
                "level={level} 第 {i} 点 x={x:.2} 越出柱宽"
            );
            assert!(
                y >= top - 0.001 && y <= (by + bh) as f32 + 0.001,
                "level={level} 第 {i} 点 y={y:.2} 越出填充高度 [{top}..{}]",
                by + bh
            );
        }
    }
}

/// **真渲染验证**：圆角矩形确实画出了像素，且尖角被切掉。
///
/// 前面的测试只数顶点 —— 顶点顺序错了、或者被背面剔除，都会「有顶点但没像素」。
/// 所以这里真的渲一帧看像素。本机 GPU 可用（`karaoke.rs` 同样依赖）。
///
/// 判据按几何算死：块 24×24 起点 (20,20)、半径 6 ⇒ 左上弧心 (26,26)。
/// - (32,32) 在块正中 ⇒ 必须实心；
/// - (20,20) 像素中心 (20.5,20.5) 到弧心距离 7.78 > 6 ⇒ 必须**不被覆盖**；
/// - (26,20) 像素中心 (26.5,20.5)：x 在直边 [26,38] 内 ⇒ 必须实心。
///
/// 证伪：把三角扇的 `center` 换成某个角点（产生退化三角）⇒ 中心像素消失 ⇒ 红。
#[test]
fn rounded_rect_actually_paints_and_clips_corners() {
    let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");
    let mut scene = Scene::new(64, 64);
    scene.push_rect(0, 0, 64, 64, Rgba8::rgba(0, 0, 0, 255));
    scene.push_round_rect(Rect::from_xywh(20, 20, 24, 24), 6, Rgba8::rgba(255, 255, 255, 255));
    let frame = gpu.render(&scene).expect("渲染失败");

    let solid = |x: u32, y: u32| -> bool {
        let i = (y * frame.stride + x * 4) as usize;
        frame.pixels[i + 2] > 128 // BGRA 的 R 通道
    };
    assert!(solid(32, 32), "圆角块中心没画出来（三角扇或顶点顺序有问题）");
    assert!(solid(26, 20), "直边段没画出来");
    assert!(!solid(20, 20), "左上尖角没被切圆 —— 半径没生效");
    assert!(!solid(43, 20), "右上尖角没被切圆");
    assert!(!solid(20, 43), "左下尖角没被切圆");
}

/// level ≤ 0 / 尺寸非法 / alpha 0 时**一个顶点都不产生**（与既有语义一致）。
#[test]
fn degenerate_inputs_emit_nothing() {
    let mut s = scene();
    s.push_round_rect(Rect::from_xywh(0, 0, 0, 10), 3, SOLID);
    s.push_round_rect(Rect::from_xywh(0, 0, 10, -1), 3, SOLID);
    s.push_round_rect(Rect::from_xywh(0, 0, 10, 10), 3, Rgba8::rgba(1, 2, 3, 0));
    // at 版不收 level，退化输入体现在尺寸 / alpha 上
    s.push_bar_rounded_at(Rect::from_xywh(0, 0, 4, 0), SOLID, 2, BarEnd::Top);
    s.push_bar_rounded_at(Rect::from_xywh(0, 0, 4, 20), Rgba8::rgba(1, 2, 3, 0), 2, BarEnd::Top);
    s.push_bar_rounded_at(Rect::from_xywh(0, 0, -4, 20), SOLID, 2, BarEnd::Top);
    assert_eq!(n(&s), 0, "退化输入不该产生顶点");
}

/// 半径越大顶点越多，但**有上界**（性能预算：24 根柱不能失控）。
///
/// 证伪：把 `rounded_corner_segments` 改成恒 16 ⇒ 红（顶点数暴涨）。
#[test]
fn vertex_budget_is_bounded() {
    let mut small = scene();
    small.push_round_rect(Rect::from_xywh(0, 0, 4, 20), 2, SOLID);
    let mut big = scene();
    big.push_round_rect(Rect::from_xywh(0, 0, 20, 400), 10, SOLID);
    // 每角最多 4 段 ⇒ 边界点 ≤ 4*(4+1)=20，三角扇 ≤ 60 顶点
    assert!(n(&small) <= 60, "r=2 的柱用了 {} 个顶点，超出预算", n(&small));
    assert!(n(&big) <= 60, "r=10 用了 {} 个顶点，超出预算", n(&big));
    assert!(n(&big) >= n(&small), "半径大应该更细：{} < {}", n(&big), n(&small));
}

/// 纯色三角扇必须带上正确的预乘颜色（否则圆角会画成黑色或透明）。
#[test]
fn rounded_vertices_carry_premultiplied_color() {
    let mut s = scene();
    s.push_round_rect(Rect::from_xywh(10, 10, 20, 20), 4, Rgba8::rgba(255, 128, 0, 128));
    assert!(n(&s) > 0);
    for v in &s.vertices {
        assert_eq!(v.mode, 0.0, "圆角必须是纯色模式，不该采样纹理");
        // 预乘：alpha = 128/255 ≈ 0.502，r 应被乘过
        assert!(
            (v.color[3] - 128.0 / 255.0).abs() < 0.01,
            "alpha 预乘错：{}",
            v.color[3]
        );
        assert!((v.color[0] - 128.0 / 255.0).abs() < 0.01, "r 未预乘：{}", v.color[0]);
        assert!(v.color[2].abs() < 0.01, "b 应为 0，实际 {}", v.color[2]);
    }
}

/// `Rect` 版入口不受影响（回归保护：既有调用点行为不变）。
#[test]
fn existing_push_rect_unchanged() {
    let mut s = scene();
    s.push_rect(1, 2, 3, 4, SOLID);
    assert_eq!(n(&s), 6, "push_rect 的顶点数被改动了");
    let r = Rect::from_xywh(0, 0, 10, 10);
    assert_eq!(r.w, 10);
}
