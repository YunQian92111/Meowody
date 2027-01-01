// SPDX-License-Identifier: GPL-3.0-only
//! 图元着色器：把 NDC 坐标的四边形画成纯色 / 封面贴图 / 任务栏背景贴图（预乘 alpha）。
//!
//! 顶点属性（与 [`crate::scene::GpuVertex`] 一一对应）：
//! - `@location(0) pos: vec2<f32>` —— **NDC**（-1..1；CPU 侧已由像素坐标转换，见 [`crate::scene::Scene::to_ndc`]）
//! - `@location(1) color: vec4<f32>` —— **预乘** RGBA，0..1
//! - `@location(2) uv: vec2<f32>` —— 纹理坐标（封面 / 背景贴图）
//! - `@location(3) mode: f32` —— 着色模式（纯色 / 封面 / 背景）
//!
//! 为什么在 CPU 侧就把像素坐标转成 NDC、而不是传一个 uniform 分辨率：这样每次改尺寸
//! 不需要重写 uniform 缓冲；任务栏旋转/DPI 变化时只是重建顶点，管线与绑定组都不变。

/// 图元 WGSL 源码。
///
/// 一条管线同时画纯色矩形、封面贴图与任务栏背景贴图，靠顶点里的 `mode` 分支：
/// - `mode == 0`：直接输出 `color`（背景块、进度条、频谱柱、按钮图标）；
/// - `mode == 1`：采样 `cover_tex` 再乘 `color`（不透明封面，直通颜色）；
/// - `mode == 2`：采样 `backdrop_tex`（CPU 烘好的**预乘** RGBA 背景），只乘 `color.a`
///   做淡入淡出。
///
/// 为什么不分三条管线：封面与背景各只有一处，
/// 为它单开一条管线 + 一次额外 pass 不划算；而 `mode` 分支是**每个顶点常量**，
/// 同一三角形内不会发散，性能上等于没有分支。
///
/// `@group(0)` 的四个绑定成对出现：封面（`cover_tex`/`cover_sampler`）与背景
/// （`backdrop_tex`/`backdrop_sampler`）。两条采样路径的语义不同：
/// - 封面纹理是不透明的直通 RGBA，所以先反预乘 `color`、采样后再按 alpha 预乘回去；
/// - 背景纹理已经是预乘 RGBA（CPU 侧按预乘口径烘好），**不能再反预乘**，
///   只按 `color.a` 整体缩放即可（`rgb * a, a * a`）。
///
/// 纹理坐标 `uv` 在纯色顶点里也有值（填 0），但那时不采样，无所谓。
/// `textureSampleLevel` 而非 `textureSample`：后者只能用在有导数信息的片段里，
/// 这里分支后编译器要求一致的控制流；`textureSampleLevel(.., 0.0)` 等价于
/// 「取第 0 级 mip」，而我们的封面/背景纹理都只有一级，语义完全一致。
pub const PRIMITIVES: &str = r#"
struct VertexOutput {
    @builtin(position) pos: vec4<f32>,
    @location(0) color: vec4<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) @interpolate(flat) mode: f32,
};

@vertex
fn vs_main(
    @location(0) pos: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) mode: f32,
) -> VertexOutput {
    var out: VertexOutput;
    // 入参已经是 NDC（CPU 侧换算好），这里只补 z/w。
    out.pos = vec4<f32>(pos, 0.0, 1.0);
    out.color = color;
    out.uv = uv;
    out.mode = mode;
    return out;
}

@group(0) @binding(0) var cover_tex: texture_2d<f32>;
@group(0) @binding(1) var cover_sampler: sampler;
@group(0) @binding(2) var backdrop_tex: texture_2d<f32>;
@group(0) @binding(3) var backdrop_sampler: sampler;

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    if (in.mode < 0.5) {
        return in.color;
    }
    if (in.mode < 1.5) {
        // 封面纹理本身是不透明的 RGBA8，采样值已是直通颜色；与预乘后的 color
        // 相乘时先把 color 反预乘回来，否则半透明 tint 会让封面整体偏暗。
        let a = in.color.a;
        let straight = select(vec4<f32>(0.0), in.color / a, a > 0.0);
        let tex = textureSampleLevel(cover_tex, cover_sampler, in.uv, 0.0);
        // 乘完再按 tint 的 alpha 预乘回去，与管线的 PREMULTIPLIED 混合一致。
        return vec4<f32>(tex.rgb * straight.rgb * a, tex.a * a);
    }
    // mode >= 1.5：任务栏背景。纹理是 CPU 烘好的**预乘** RGBA（边缘羽化已在
    // alpha 里），不能再反预乘，也不能再乘 color.rgb（那会把它当直通色拉暗）。
    // 只按顶点 alpha 整体缩放：rgb 与 a 同乘 opacity，结果仍是合法的预乘色。
    let tex = textureSampleLevel(backdrop_tex, backdrop_sampler, in.uv, 0.0);
    return vec4<f32>(tex.rgb * in.color.a, tex.a * in.color.a);
}
"#;

/// 旋转合成着色器：把一张**横向**的文字纹理按 90° 旋转采样进目标。
///
/// # 为什么需要它
///
/// 竖排任务栏（Left/Right）的 host 是 **48 宽 × 360 高**。如果直接在这个窄条里
/// 排版横排文字，cosmic-text 会逐字折行（实测：「作词：胡如虹」被拆成一列竖字），
/// 完全不可读。
///
/// 正确做法与需求 §5.3「横竖为同一结构沿中心点旋转 90 度」一致：
/// 先把文字在**横向坐标系**（360×48）里排版并渲染到中间纹理，再整体旋转 90° 贴回。
/// 这样字形本身是正的，只是整块内容转过来 —— 与任务栏上其他文字（时钟、图标）的观感一致。
///
/// `dir` 取值 +1 = 顺时针（左侧任务栏）、-1 = 逆时针（右侧任务栏）。
pub const ROTATE_BLIT: &str = r#"
struct VertexOutput {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VertexOutput {
    // 全屏三角形对（覆盖 [-1,1]^2）
    var p = array<vec2<f32>, 6>(
        vec2<f32>(-1.0, -1.0), vec2<f32>(1.0, -1.0), vec2<f32>(-1.0, 1.0),
        vec2<f32>(-1.0, 1.0), vec2<f32>(1.0, -1.0), vec2<f32>(1.0, 1.0),
    );
    var uv = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 1.0), vec2<f32>(1.0, 1.0), vec2<f32>(0.0, 0.0),
        vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 1.0), vec2<f32>(1.0, 0.0),
    );
    var out: VertexOutput;
    out.pos = vec4<f32>(p[vi], 0.0, 1.0);
    out.uv = uv[vi];
    return out;
}

struct RotParams {
    // 目标（屏幕朝向）尺寸
    dst: vec2<f32>,
    // 旋转方向：+1 顺时针、-1 逆时针
    dir: f32,
    // 主轴尾端渐隐带宽（屏幕朝向像素）。0 = 关闭。
    fade_px: f32,
    // 渐隐**只**作用在这个交叉轴区间（屏幕朝向像素，start/end）。
    // start >= end 视为「不限区间」= 整宽。
    fade_cross: vec2<f32>,
};

@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_sampler: sampler;
@group(0) @binding(2) var<uniform> params: RotParams;

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    // 目标像素坐标（左上原点）
    let dst_px = vec2<f32>(in.uv.x * params.dst.x, in.uv.y * params.dst.y);
    // 目标尺寸：dst.x = 短边（48），dst.y = 长边（360）
    // 源纹理尺寸与之互换：(长边, 短边) = (360, 48)
    let w = params.dst.x;
    let h = params.dst.y;

    // 必须与 CPU 侧 `TextLayer::unrotate_rect` **严格互逆**，且方向必须符合
    // 需求 §5.3「左侧顺时针 90、右侧逆时针 90」。
    //
    // 顺时针（Left, dir>0）：  src_x = dst_y ,  src_y = w - dst_x
    // 逆时针（Right, dir<0）： src_x = h - dst_y , src_y = dst_x
    //
    // 推导：设中间纹理 SW×SH（= dst 高×宽 = 360×48）。
    //   顺时针旋转：源左上角落到目标右上角 ⇒ dst(dx,dy) = mid(dy, SH-1-dx)
    //   逆时针旋转：源左上角落到目标左下角 ⇒ dst(dx,dy) = mid(SW-1-dy, dx)
    // 再按 `unrotate_rect` 的逆映射取角点即得上面的 src 表达式。
    //
    // **这两个分支曾经写反了**（+90 输出逆时针、-90 输出顺时针），单测全绿
    // 但整块歌词左右颠倒。用「横排基准图 + 手工真值旋转」逐像素比对才发现：
    // dir=-1 与真值顺时针 0 差异，dir=+1 与真值逆时针也只有 8% 差异 ——
    // 只有和**真值**比才看得出方向反了，两个分支互相比是看不出问题的。
    //
    // 注意：主轴尾端渐隐必须按**屏幕主轴**（= dst_px.y，两条分支都一样）
    // 算，**不能**按 src 的 x 算 —— 两条分支的 src.x 一个等于 dst.y、
    // 一个等于 h - dst.y，方向相反。用 src.x 会让右侧任务栏的渐隐长在顶边。
    var src: vec2<f32>;
    if (params.dir > 0.0) {
        src = vec2<f32>(dst_px.y, w - dst_px.x);
    } else {
        src = vec2<f32>(h - dst_px.y, dst_px.x);
    }
    let sz = vec2<f32>(h, w); // 源纹理尺寸 = (长边, 短边)
    let uv = src / sz;
    if (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0) {
        return vec4<f32>(0.0);
    }
    var c = textureSample(src_tex, src_sampler, uv);

    // 主轴尾端渐隐（B2'）。纹理是**预乘 alpha**，所以渐变必须同时乘 RGB 与 A，
    // 只乘 A 会让淡出的字带上「颜色还在、只是变透明」的脏边（预乘语义下
    // rgb 必须 <= a，否则混合公式会把过亮的颜色漏进背景）。
    //
    // 三个条件缺一不可：
    //   1. fade_px > 0 —— 关闭态一个字都不许动；
    //   2. 落在交叉轴区间内 —— 竖排时当前行与下一行**共用同一段主轴范围**
    //      （`layout.rs::seg()` 给两行同一个 main_start/main_len），
    //      不限区间会把下一行的尾部一起淡掉，而它是静态预告；
    //   3. 落在主轴尾端的渐隐带内。
    if (params.fade_px > 0.0) {
        let in_cross = params.fade_cross.y <= params.fade_cross.x
            || (dst_px.x >= params.fade_cross.x && dst_px.x < params.fade_cross.y);
        let band_start = h - params.fade_px;
        if (in_cross && dst_px.y > band_start) {
            // 线性：带起点 1.0 → 槽尾 0.0，与 CPU 侧 `edge_fade_alpha` 同口径。
            let k = clamp((h - dst_px.y) / params.fade_px, 0.0, 1.0);
            c = c * k;
        }
    }
    return c;
}
"#;

/// 横排右缘渐隐合成着色器（批次 6）：把一整幅**直立**文字离屏纹理贴回主目标，
/// 并在屏幕 x 方向把渐隐带 `[fade_end - fade_px, fade_end]` 线性淡到 0。
///
/// # 为什么需要它
///
/// 横排长句原先在歌词槽末端被 `TextBounds` 硬裁（一个字被切一半）。需求要求
/// 「不硬裁、不压右侧图标」：在槽尾留 16 Epx 的线性渐隐带。glyphon 只能整项
/// 一个颜色，表达不了「段尾淡出」，所以和竖排的 `ROTATE_BLIT` 一样放到合成
/// 阶段逐像素做 —— 区别只是这里不旋转、直接 1:1 贴回。
///
/// 纹理是**预乘 alpha**，所以渐变必须同时乘 RGB 与 A（同 `ROTATE_BLIT` 的
/// 渐隐口径）：`k = clamp((fade_end - x) / fade_px, 0, 1)`。
///
/// `fade_px <= 0` 或 `fade_end <= fade_px` 时 `k` 在整幅上都 >= 1（或直接跳过），
/// 等价于不渐隐。
pub const UPRIGHT_FADE: &str = r#"
struct VertexOutput {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VertexOutput {
    var p = array<vec2<f32>, 6>(
        vec2<f32>(-1.0, -1.0), vec2<f32>(1.0, -1.0), vec2<f32>(-1.0, 1.0),
        vec2<f32>(-1.0, 1.0), vec2<f32>(1.0, -1.0), vec2<f32>(1.0, 1.0),
    );
    var uv = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 1.0), vec2<f32>(1.0, 1.0), vec2<f32>(0.0, 0.0),
        vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 1.0), vec2<f32>(1.0, 0.0),
    );
    var out: VertexOutput;
    out.pos = vec4<f32>(p[vi], 0.0, 1.0);
    out.uv = uv[vi];
    return out;
}

struct FadeParams {
    // 目标尺寸（物理像素）
    dst: vec2<f32>,
    // 渐隐带宽（物理像素）。0 = 关闭。
    fade_px: f32,
    // 渐隐带右端（物理像素 x；在此处 alpha = 0）。
    fade_end: f32,
};

@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_sampler: sampler;
@group(0) @binding(2) var<uniform> params: FadeParams;

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    // 目标像素坐标（左上原点）：uv 原点在左上，与离屏纹理同向 1:1。
    let dst_px = vec2<f32>(in.uv.x * params.dst.x, in.uv.y * params.dst.y);
    var c = textureSample(src_tex, src_sampler, in.uv);
    if (params.fade_px > 0.0) {
        let band_start = params.fade_end - params.fade_px;
        if (dst_px.x > band_start) {
            // 线性：带起点 1.0 → 带右端 0.0；与竖排 `ROTATE_BLIT` 的渐隐同口径。
            let k = clamp((params.fade_end - dst_px.x) / params.fade_px, 0.0, 1.0);
            c = c * k;
        }
    }
    return c;
}
"#;
