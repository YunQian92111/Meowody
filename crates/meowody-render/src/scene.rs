// SPDX-License-Identifier: GPL-3.0-only
//! 一帧要画的图元集合（CPU 侧）。
//!
//! # 坐标系
//!
//! 顶点使用**屏幕朝向的像素坐标**：左上角 `(0,0)`、X 向右、Y 向下，与
//! `meowody-core::compute_layout` 的输出口径完全一致（见 `crates/meowody-core/src/layout.rs`
//! 的「坐标系」文档）。布局层已经把四向任务栏的差异吸收掉了，渲染层不再做旋转。
//!
//! 文字是唯一的例外：竖排任务栏时字形本身要转 90°，那属于文字绘制（M7），
//! 由 `Scene::rotation_deg` 告诉文字层，本层不参与。

use bytemuck::{Pod, Zeroable};

use crate::color::Rgba8;
use crate::gpu::premultiplied_f32;
use meowody_core::Rect;

/// 传给 GPU 的顶点（与 `shader::PRIMITIVES` 的 `@location` 对应）。
///
/// `#[repr(C)]` + `Pod`：直接 `bytemuck::cast_slice` 上传。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Pod, Zeroable)]
pub struct GpuVertex {
    /// NDC 坐标（-1..1，Y 向上）。
    pub ndc: [f32; 2],
    /// 预乘 alpha 的 RGBA（0..1）。
    pub color: [f32; 4],
    /// 纹理坐标（0..1）。
    ///
    /// 纯色矩形也会填一个值，但那时 [`Self::mode`] 为 0，着色器不采样。
    pub uv: [f32; 2],
    /// 着色模式：`0` = 纯色（直接用 `color`），`1` = 采样封面纹理再乘 `color`，
    /// `2` = 采样任务栏背景纹理（已预乘）再按 `color.a` 淡入淡出。
    ///
    /// 用一个标量而不是"有没有纹理"的绑定组切换：**同一条管线、同一次 draw**
    /// 就能把背景块、背景图与封面图混着画完。为一张 48×48 的封面或整帧背景
    /// 单开一条管线既没必要，也会把 `render_into` 拆成多趟 pass。
    pub mode: f32,
}

impl GpuVertex {
    /// 占位顶点（顶点缓冲扩容时用来填充，不会被绘制）。
    pub const ZERO: Self = Self {
        ndc: [0.0, 0.0],
        color: [0.0, 0.0, 0.0, 0.0],
        uv: [0.0, 0.0],
        mode: 0.0,
    };

    /// 一个纯色顶点（`mode = 0`，不着色器不采样纹理）。
    const fn solid(ndc: [f32; 2], color: [f32; 4]) -> Self {
        Self {
            ndc,
            color,
            uv: [0.0, 0.0],
            mode: 0.0,
        }
    }

    /// 一个贴图顶点（`mode = 1`，采样封面纹理）。
    const fn textured(ndc: [f32; 2], color: [f32; 4], uv: [f32; 2]) -> Self {
        Self {
            ndc,
            color,
            uv,
            mode: 1.0,
        }
    }

    /// 一个背景顶点（`mode = 2`，采样任务栏背景纹理）。
    ///
    /// 背景纹理是 CPU 烘好的**预乘** RGBA（圆角 / 羽化已烘进 alpha），着色器
    /// 只乘 `color.a` 做整体淡入淡出；`color.rgb` 填 1.0 占位即可。
    const fn backdrop(ndc: [f32; 2], color: [f32; 4], uv: [f32; 2]) -> Self {
        Self {
            ndc,
            color,
            uv,
            mode: 2.0,
        }
    }
}

/// 频谱柱的显示状态（M6 填数据，M2 先留好接口）。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BarState {
    /// 柱数。
    pub count: u32,
    /// 每根柱子归一化后的高度（0..1），长度 >= `count` 时只取前 `count` 个。
    pub levels: [f32; 32],
    /// 每根柱子归一化后的**峰值**（0..1，恒 >= 对应 `levels[i]`），
    /// 只取前 `count` 个，且峰值设有上限帽（P1-4）。
    pub peaks: [f32; 32],
}

impl BarState {
    /// 柱数是否合法（§FR-4：9..=32）。
    pub fn is_valid_count(count: u32) -> bool {
        (9..=32).contains(&count)
    }

    /// 取第 `i` 根柱的高度，越界或非法值返回 0（并被夹到 0..1）。
    pub fn level(&self, i: u32) -> f32 {
        if i >= self.count || i as usize >= self.levels.len() {
            return 0.0;
        }
        self.levels[i as usize].clamp(0.0, 1.0)
    }

    /// 取第 `i` 根柱的峰值，越界或非法值返回 0（并被夹到 0..1）。
    pub fn peak(&self, i: u32) -> f32 {
        if i >= self.count || i as usize >= self.peaks.len() {
            return 0.0;
        }
        self.peaks[i as usize].clamp(0.0, 1.0)
    }
}

/// 圆角三角化里「一个角」的几何：`(尖角点, 弧心, 起始角)`。
///
/// 抽出来只为消掉 `[((f32,f32),(f32,f32),f32); 4]` 这种读不懂的裸类型。
type Corner = ((f32, f32), (f32, f32), f32);

/// 四个角要不要圆，顺序固定为 `[左上, 右上, 右下, 左下]`。
///
/// 抽成具名类型而不是裸 `[bool; 4]`：调用点写 `[true, false, true, false]`
/// 完全读不出哪个角是哪个（clippy 也报 `complex_type`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Corners(pub [bool; 4]);

impl Corners {
    /// 四端都圆。
    pub const ALL: Self = Self([true, true, true, true]);
}

/// 频谱柱的**自由端**在哪一侧（靠基线那一侧保持直角）。
///
/// 朝向必须由调用方给：竖排任务栏里柱是横向生长的（自由端在左或右），
/// 横排里是纵向的（在上或下）。渲染层不猜布局。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarEnd {
    Top,
    Bottom,
    Left,
    Right,
}

impl BarEnd {
    /// 该自由端对应「哪些角要圆」。靠基线那一侧保持直角 ——
    /// 根部圆了会从基线上缩进去，看着像柱没贴住边。
    const fn corners(self) -> Corners {
        // 顺序 = [左上, 右上, 右下, 左下]
        Corners(match self {
            BarEnd::Top => [true, true, false, false],
            BarEnd::Bottom => [false, false, true, true],
            BarEnd::Left => [true, false, false, true],
            BarEnd::Right => [false, true, true, false],
        })
    }
}

/// [`Scene::mark`] 返回的末尾游标：供 [`Scene::scale_alpha_since`] 限定缩放范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SceneMark {
    vertices: usize,
    texts: usize,
}

/// 待渲染的一帧。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Scene {
    /// 目标宽（物理像素）。
    pub width: u32,
    /// 目标高（物理像素）。
    pub height: u32,
    /// 布局给出的旋转角度（0 / 90 / -90），只给文字层用。
    pub rotation_deg: i32,
    /// 旋转层在主轴上**尾端**的 alpha 渐隐（屏幕朝向像素，`0.0` = 关闭）。
    ///
    /// # 为什么直立层能逐格淡、旋转层不能
    ///
    /// 直立层（竖排的一格一个字）每个字是一个 `TextItem`，按各自 `rect.y`
    /// 乘 `edge_fade_alpha` 即可（见 `session.rs` 的 `push_vertical_mixed_impl`）。
    ///
    /// 旋转段（英文/数字整段躺下）**整段只对应一个 `TextItem`**，而
    /// `clip_to_slot` 会把它沿主轴夹到槽位本身 —— 段比槽长时交集恒等于整个槽，
    /// 于是 `rect.y` 恒等于**槽顶**，`edge_fade_alpha(槽顶, 槽底, band)` 恒等于
    /// `1.0`。一个 `TextItem` 只有一个 `color.a`，**物理上无法**表达「段尾淡出」。
    ///
    /// 唯一的出路是在旋转合成的着色器里按**屏幕 y** 逐像素乘一个渐变
    /// （见 `gpu::shader::ROTATE_BLIT` 与 `gpu::RotBlit`）。渐隐带落在中间
    /// 纹理的 x 轴上（= 屏幕主轴 y），所以是纯片元运算，**零额外帧**。
    pub rot_edge_fade_px: f32,
    /// 旋转层渐隐**只作用在哪个交叉轴区间**（屏幕朝向像素，`None` = 整宽）。
    ///
    /// # 为什么必须限区间
    ///
    /// 竖排时当前行与下一行**共用同一段主轴范围**（`layout.rs` 的 `seg()`
    /// 给两行同一个 `main_start`/`main_len`，只有交叉轴起止不同）。
    /// 渐隐按主轴算，若作用到整幅宽度，下一行（与当前行并排的那一列）
    /// 的尾部也会一起被淡掉 —— 而下一行是静态预告，不该有渐隐。
    ///
    /// CPU 侧把「当前行交叉轴区间」换算成中间纹理的 y 区间交给片元着色器。
    pub rot_edge_fade_cross: Option<(i32, i32)>,
    /// 三角形顶点列表（每 3 个一组）。
    pub vertices: Vec<GpuVertex>,
    /// 这一帧要画的文字（M7）。图元与文字分开存：图元走自定义管线，
    /// 文字走 glyphon 的 pipeline，两者在同一个 `RenderPass` 里先后绘制。
    pub texts: Vec<crate::text::TextItem>,
}

impl Scene {
    /// 把**已预乘**的 RGBA 按覆盖率 `k`（0..1）等比缩放。
    ///
    /// 预乘颜色可以整体乘一个标量：`(r,g,b,a)·k` 恰好等于「覆盖率 k 的像素」应
    /// 贡献的预乘值 —— 与 `BlendState::PREMULTIPLIED_ALPHA_BLENDING` 的
    /// `src·1 + dst·(1−src.a)` 语义一致，**不需要先反预乘再乘回去**。
    ///
    /// 这是 [`Self::push_arc`] 羽化带的唯一算式（见 [`Self::ARC_FEATHER_PX`]）。
    pub(crate) fn scale_premultiplied(c: [f32; 4], k: f32) -> [f32; 4] {
        [c[0] * k, c[1] * k, c[2] * k, c[3] * k]
    }
    /// 新建空场景。
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            rotation_deg: 0,
            rot_edge_fade_px: 0.0,
            rot_edge_fade_cross: None,
            vertices: Vec::new(),
            texts: Vec::new(),
        }
    }

    /// 设置旋转角（只影响文字层）。
    pub fn with_rotation(mut self, deg: i32) -> Self {
        self.rotation_deg = deg;
        self
    }

    /// 设置旋转层在主轴尾端的渐隐带宽（屏幕朝向像素，`0.0` = 关闭）。
    ///
    /// 只对**旋转层**（`vertical == false` 的项）生效，且由
    /// `ROTATE_BLIT` 在片元阶段按屏幕 y 逐像素乘。见
    /// [`Self::rot_edge_fade_px`] 的文档。
    pub fn with_rot_edge_fade(mut self, band_px: f32, cross: Option<(i32, i32)>) -> Self {
        self.rot_edge_fade_px = band_px;
        self.rot_edge_fade_cross = cross;
        self
    }

    /// 清空图元，保留尺寸与旋转（逐帧复用，避免每帧重新分配）。
    pub fn clear(&mut self) {
        self.vertices.clear();
        self.texts.clear();
    }

    /// 加一项文字（M7）。
    pub fn push_text(&mut self, item: crate::text::TextItem) {
        if !item.is_empty() {
            self.texts.push(item);
        }
    }

    /// 是否没有任何要画的内容（图元与文字都空）。
    pub fn is_empty(&self) -> bool {
        self.vertices.is_empty() && self.texts.is_empty()
    }

    /// 把像素坐标转成 NDC。
    ///
    /// NDC 的 Y 轴向上，屏幕坐标 Y 轴向下，所以 `y` 要翻转。
    fn to_ndc(&self, x: f32, y: f32) -> [f32; 2] {
        // 宽或高为 0 时返回中心点，避免除零产出 NaN（整帧本来也会被跳过）。
        if self.width == 0 || self.height == 0 {
            return [0.0, 0.0];
        }
        let w = self.width as f32;
        let h = self.height as f32;
        [x / w * 2.0 - 1.0, 1.0 - y / h * 2.0]
    }

    /// 画一个**轴对齐矩形**（像素坐标，`w`/`h` 为 0 或负则忽略）。
    ///
    /// 颜色在 CPU 侧预乘（[`premultiplied_f32`]），与管线的
    /// `BlendState::PREMULTIPLIED_ALPHA_BLENDING` 一致。
    pub fn push_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: Rgba8) {
        if w <= 0 || h <= 0 || color.a == 0 {
            return;
        }
        let (x0, y0) = (x as f32, y as f32);
        let (x1, y1) = ((x + w) as f32, (y + h) as f32);
        let c = premultiplied_f32(color);

        let tl = self.to_ndc(x0, y0);
        let tr = self.to_ndc(x1, y0);
        let bl = self.to_ndc(x0, y1);
        let br = self.to_ndc(x1, y1);

        self.vertices.push(GpuVertex::solid(tl, c));
        self.vertices.push(GpuVertex::solid(bl, c));
        self.vertices.push(GpuVertex::solid(tr, c));

        self.vertices.push(GpuVertex::solid(tr, c));
        self.vertices.push(GpuVertex::solid(bl, c));
        self.vertices.push(GpuVertex::solid(br, c));
    }

    /// 画一张图片（封面）到指定矩形。
    ///
    /// `tint` 用来做整体不透明度/淡入淡出（与纹理采样值相乘）。传纯白 255 即原图。
    ///
    /// **调用方必须先让 `GpuContext` 上传同名纹理**（见 [`crate::gpu::GpuContext::set_cover`]）。
    /// 纹理只支持一张：封面在界面上永远只有一处，多张会白白多占显存与一组绑定。
    /// 整帧任务栏背景走 [`Self::push_backdrop`]（`mode = 2`，另一张纹理）。
    pub fn push_image(&mut self, r: Rect, tint: Rgba8) {
        if r.w <= 0 || r.h <= 0 {
            return;
        }
        self.push_image_f32(r.x as f32, r.y as f32, (r.x + r.w) as f32, (r.y + r.h) as f32, tint);
    }

    /// v2.1 B4 §3.5：浮点矩形版的封面贴图（悬停上浮 `cover_lift` 不再提前取整）。
    ///
    /// `(x0,y0)` 左上、`(x1,y1)` 右下，单位物理像素；与 [`Self::push_image`] 的
    /// 顶点顺序 / UV 约定完全相同（矩形合法时两版像素位置在整数坐标下逐位一致）。
    pub fn push_image_f32(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, tint: Rgba8) {
        if !(x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite())
            || x1 <= x0
            || y1 <= y0
            || tint.a == 0
        {
            return;
        }
        let c = premultiplied_f32(tint);

        let tl = self.to_ndc(x0, y0);
        let tr = self.to_ndc(x1, y0);
        let bl = self.to_ndc(x0, y1);
        let br = self.to_ndc(x1, y1);

        self.vertices.push(GpuVertex::textured(tl, c, [0.0, 0.0]));
        self.vertices.push(GpuVertex::textured(bl, c, [0.0, 1.0]));
        self.vertices.push(GpuVertex::textured(tr, c, [1.0, 0.0]));

        self.vertices.push(GpuVertex::textured(tr, c, [1.0, 0.0]));
        self.vertices.push(GpuVertex::textured(bl, c, [0.0, 1.0]));
        self.vertices.push(GpuVertex::textured(br, c, [1.0, 1.0]));
    }

    /// 封面贴图的「整体提亮」版本：在 `tint` 基础上把直通 RGB 乘一个提亮系数。
    ///
    /// 悬停反馈用它代替「叠一层白色圆角矩形」：
    /// - 真封面是不透明圆角贴图，采样 RGB 乘 `boost` 即整张封面轻微提亮；
    /// - 透明底占位图只有图形像素有非零 RGB/alpha，透明区域采样为 0，
    ///   所以提亮只作用在图形本身，不会在图标四周糊出一个方块；
    /// - 纹理 alpha 不变，圆角/抗锯齿边缘形状保持原样。
    ///
    /// `boost` 夹到 `0.0..=2.0`，非有限值按 `1.0`；`boost == 1.0` 与
    /// [`Self::push_image_f32`] 等价。顶点色按预乘口径写入（RGB 乘 `boost`、alpha 不变），
    /// 着色器反预乘后正好得到 `tint.rgb * boost`。
    pub fn push_image_boost_f32(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, tint: Rgba8, boost: f32) {
        if !(x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite())
            || x1 <= x0
            || y1 <= y0
            || tint.a == 0
        {
            return;
        }
        let b = if boost.is_finite() { boost.clamp(0.0, 2.0) } else { 1.0 };
        let mut c = premultiplied_f32(tint);
        c[0] *= b;
        c[1] *= b;
        c[2] *= b;

        let tl = self.to_ndc(x0, y0);
        let tr = self.to_ndc(x1, y0);
        let bl = self.to_ndc(x0, y1);
        let br = self.to_ndc(x1, y1);

        self.vertices.push(GpuVertex::textured(tl, c, [0.0, 0.0]));
        self.vertices.push(GpuVertex::textured(bl, c, [0.0, 1.0]));
        self.vertices.push(GpuVertex::textured(tr, c, [1.0, 0.0]));

        self.vertices.push(GpuVertex::textured(tr, c, [1.0, 0.0]));
        self.vertices.push(GpuVertex::textured(bl, c, [0.0, 1.0]));
        self.vertices.push(GpuVertex::textured(br, c, [1.0, 1.0]));
    }

    /// 记录当前场景末尾位置，供 [`Self::scale_alpha_since`] 做图层整体透明度交叉。
    pub fn mark(&self) -> SceneMark {
        SceneMark {
            vertices: self.vertices.len(),
            texts: self.texts.len(),
        }
    }

    /// v2.1 B4 场景切换：把 `mark` 之后新增的图元/文字整体乘上透明度系数 `k`（0..=1）。
    ///
    /// 用于「结构不同的层叠画各自乘 `(1−t)`、`t` alpha」：旧场景层画完即乘 `1−t`，
    /// 新场景层画完乘 `t`，不做任何几何插值。顶点颜色是预乘 RGBA，整体乘标量
    /// 正是按覆盖率缩放；文字只改 alpha（正文 / 逐字亮色）。
    pub fn scale_alpha_since(&mut self, mark: SceneMark, k: f32) {
        let k = if k.is_finite() { k.clamp(0.0, 1.0) } else { 0.0 };
        if k >= 1.0 {
            return;
        }
        let vstart = mark.vertices.min(self.vertices.len());
        for v in &mut self.vertices[vstart..] {
            for c in &mut v.color {
                *c *= k;
            }
        }
        let tstart = mark.texts.min(self.texts.len());
        let scale_u8 = |a: u8| -> u8 { (a as f32 * k).round().clamp(0.0, 255.0) as u8 };
        for t in &mut self.texts[tstart..] {
            t.color.a = scale_u8(t.color.a);
            t.lit_color.a = scale_u8(t.lit_color.a);
        }
    }

    /// 画整帧任务栏背景（`mode = 2`，采样 `GpuContext::set_backdrop` 上传的预乘纹理）。
    ///
    /// `opacity` 是整体淡入淡出系数（0..1）：顶点颜色固定 `[1,1,1,opacity]`，着色器
    /// 只取 `color.a`，把它同时乘到背景的预乘 rgb 与 a 上。`opacity <= 0`（或 NaN）、
    /// 空矩形直接返回 —— 隐藏时零顶点、零成本。
    ///
    /// 与 [`Self::push_image`] 一样是**轴对齐**的：不应用 [`Self::rotation_deg`]
    /// （那只影响文字层），四向任务栏的坐标已由布局层按屏幕朝向换算好。
    /// 圆角与羽化不在顶点 / 着色器里做 —— 那是 CPU 烘背景时按整帧画好的形状；
    /// 这里只是把整张纹理原样铺到 `r` 上（uv 0..1 覆盖全图）。
    pub fn push_backdrop(&mut self, r: Rect, opacity: f32) {
        // NaN 也必须直接返回：`opacity <= 0.0` 对 NaN 为 false，故显式补 `is_nan()`，
        // 与 `!(opacity > 0.0)` 的语义完全等价。
        if r.w <= 0 || r.h <= 0 || opacity <= 0.0 || opacity.is_nan() {
            return;
        }
        let c = [1.0, 1.0, 1.0, opacity.clamp(0.0, 1.0)];

        let (x0, y0) = (r.x as f32, r.y as f32);
        let (x1, y1) = ((r.x + r.w) as f32, (r.y + r.h) as f32);
        let tl = self.to_ndc(x0, y0);
        let tr = self.to_ndc(x1, y0);
        let bl = self.to_ndc(x0, y1);
        let br = self.to_ndc(x1, y1);

        // 顶点顺序与 UV 约定和 push_image 逐项一致（两个三角形，共边 tl–br）。
        self.vertices.push(GpuVertex::backdrop(tl, c, [0.0, 0.0]));
        self.vertices.push(GpuVertex::backdrop(bl, c, [0.0, 1.0]));
        self.vertices.push(GpuVertex::backdrop(tr, c, [1.0, 0.0]));

        self.vertices.push(GpuVertex::backdrop(tr, c, [1.0, 0.0]));
        self.vertices.push(GpuVertex::backdrop(bl, c, [0.0, 1.0]));
        self.vertices.push(GpuVertex::backdrop(br, c, [1.0, 1.0]));
    }

    /// 画一张图片（封面）到指定矩形，并绕矩形中心旋转 `degrees` 度。
    ///
    /// # 为什么旋转在 CPU 侧做（改 4 个顶点），不进着色器
    ///
    /// 圆盘旋转是**刚体旋转**：转动不改变形状，也不改变纹理采样坐标，
    /// 只需要把四个角点绕中心转一下再换成 NDC。放到着色器里要：
    /// ①给每个顶点多传 2 个 attribute（中心坐标）、②在 `PRIMITIVES` 里做
    /// 2×2 旋转矩阵、③改管线布局（`gpu.rs` 的 `build_pipeline`）。
    /// 三件事都只为省 6 个顶点 —— 不划算。
    ///
    /// 另一个好处：**遮罩做一次就永远正确**。圆是旋转不变的，
    /// 所以圆形 alpha 遮罩在上传封面纹理时做一次（见 `GpuContext::set_cover`），
    /// 旋转之后边缘仍然是圆的。若改成着色器里按 `dot(p−c, p−c) < r²` 逐像素求交，
    /// 旋转后要跟着算圆心的变换，而且永远比现在贵。
    ///
    /// `degrees` 为 0 时与 [`push_image`] 完全一致（同一批顶点的顺序也不变，
    /// 所以调用方可以把这条当成「带角度的 push_image」无条件使用）。
    pub fn push_image_rotated(&mut self, r: Rect, tint: Rgba8, degrees: f32) {
        if r.w <= 0 || r.h <= 0 || tint.a == 0 {
            return;
        }
        let (cx, cy) = (r.x as f32 + r.w as f32 / 2.0, r.y as f32 + r.h as f32 / 2.0);
        let c = premultiplied_f32(tint);
        // 角度为 0（或非有限值）时走原路径：省一次三角函数，也保证与 `push_image`
        // 逐顶点一致（有测试钉住这一点）。
        let (sin, cos) = if degrees.is_finite() && degrees != 0.0 {
            let rad = degrees.to_radians();
            (rad.sin(), rad.cos())
        } else {
            (0.0, 1.0)
        };
        // 角点绕中心转：p' = c + R(θ)·(p − c)。
        // 顺时针为正（与 `rotation_deg = 90` 的「左侧任务栏顺时针」同向），
        // 所以在屏幕坐标系（y 向下）里用标准旋转矩阵即可 ——
        // y 轴向下会让 θ 的视觉方向自动变成顺时针，不需要额外取反。
        let rot = |x: f32, y: f32| -> (f32, f32) {
            let (dx, dy) = (x - cx, y - cy);
            (cx + dx * cos - dy * sin, cy + dx * sin + dy * cos)
        };
        let (x0, y0) = (r.x as f32, r.y as f32);
        let (x1, y1) = ((r.x + r.w) as f32, (r.y + r.h) as f32);
        let tl = rot(x0, y0);
        let tr = rot(x1, y0);
        let bl = rot(x0, y1);
        let br = rot(x1, y1);
        // UV 不跟着转：转的是「贴图所在的位置」，不是贴图本身
        // —— 这正是「圆盘在转」而不是「纹理在转」的区别。
        // 对圆形遮罩过的封面两者视觉相同；但若将来换成非圆形封面，
        // 只有不转 UV 才是「盘面跟着转」。
        self.vertices
            .push(GpuVertex::textured(self.to_ndc(tl.0, tl.1), c, [0.0, 0.0]));
        self.vertices
            .push(GpuVertex::textured(self.to_ndc(bl.0, bl.1), c, [0.0, 1.0]));
        self.vertices
            .push(GpuVertex::textured(self.to_ndc(tr.0, tr.1), c, [1.0, 0.0]));

        self.vertices
            .push(GpuVertex::textured(self.to_ndc(tr.0, tr.1), c, [1.0, 0.0]));
        self.vertices
            .push(GpuVertex::textured(self.to_ndc(bl.0, bl.1), c, [0.0, 1.0]));
        self.vertices
            .push(GpuVertex::textured(self.to_ndc(br.0, br.1), c, [1.0, 1.0]));
    }

    /// 画一段圆弧（环形扇）——通用圆弧图元（进度环已随 2026-12-14 用户裁决删除）。
    ///
    /// # 为什么必须分段
    ///
    /// 环不是矩形，`push_rect` 画不出来；着色器（`gpu/shader.rs` 的 `PRIMITIVES`）
    /// 只在 `mode < 0.5` 输出纯色、`mode < 1.5` 采样封面、否则采样背景，
    /// **不做任何形状求交**。
    /// 所以环只能由 CPU 侧切成若干四边形拼出来。
    ///
    /// # 分段数怎么定的（实测依据）
    ///
    /// 每段 4°：96 dpi 下中心线半径 22 Px，每段弧长 `2π×22/90 ≈ 1.54 Px`，
    /// 相邻两段的折角弦高误差 `r(1−cos2°) ≈ 0.013 Px` —— 远在亚像素以下，
    /// 肉眼看不出多边形。一圈 90 段 × **3 圈四边形**（内羽化 / 实心 / 外羽化，
    /// 见 [`Self::ARC_FEATHER_PX`]）× 6 顶点 = **1620 顶点**。
    ///
    /// # 顶点预算（改过羽化之后必须重算）
    ///
    /// 羽化把每段的 2 个三角形变成 6 个，所以环从 540 涨到 1620。
    /// 加上频谱柱（`band_count` = 16 时 96 顶点）与封面 6 顶点，
    /// 一帧约 **1722 顶点** —— `ensure_vertex_capacity` 的初始 1024 **不够**，
    /// 第一次渲染会扩容到 2048（`next_power_of_two`）。
    ///
    /// 扩容只发生一次（之后 `vertex_capacity` 就够大了），所以**不是每帧开销**，
    /// 但 `ensure_vertex_capacity` 里的「一次翻倍」注释仍然成立：
    /// **不要把 `band_count` 调到 64 以上** —— 那时频谱柱自带 768 顶点，
    /// 加上环的 1620 会到 2394，超过 2048 ⇒ 又一次扩容。
    ///
    /// 若将来要省顶点：羽化带只在外沿需要抗锯齿吗？**内外沿都要**
    /// （内沿贴着封面圆盘，硬边同样有锯齿）。所以 3 圈是下限。
    ///
    /// # 参数
    ///
    /// - `center` / `radius` / `thickness`：圆心、**中心线**半径、径向厚度。
    ///   环的内沿 = `radius − thickness/2`，外沿 = `radius + thickness/2`。
    /// - `from_deg` / `to_deg`：度，0° = 正上方（12 点方向），顺时针为正。
    ///   `to_deg` 可以大于 `from_deg + 360`（画整圈时差 360）。
    ///
    /// 逆时针（右侧任务栏）由调用方传递减范围或负角度实现 —— 这个函数只管
    /// 「从 from 扫到 to」，方向由符号决定，不在这里猜任务栏方向。
    /// 内外沿各让出 1 Px 做 alpha 渐变（解析抗锯齿）的宽度。
    ///
    /// # 为什么需要它（真机缺陷）
    ///
    /// 用户 2026-12-10 真机反馈「进度条分辨率很低、都是毛刺」。
    /// 像素取证（96 dpi、48×480 host 的第 0..48 行）：
    /// **环外沿的 alpha 从 1 直接跳到 251**（45° 对角线剖面 `[1,1,1,1,1,1,1,251,255,…]`），
    /// 中间没有任何过渡值 —— 这是**无抗锯齿硬边光栅化**的典型特征
    /// （管线是 `multisample: MultisampleState::default()`，即 1x 采样）。
    ///
    /// 封面没有这个问题，因为它上传时做了 `apply_round_rect_mask` 软边；环是纯图元，
    /// 边缘全靠光栅化的「像素中心在三角形内就算 1」，所以圆弧上每个台阶都是硬边。
    ///
    /// # 为什么用「几何羽化」而不是 MSAA / 着色器 SDF
    ///
    /// - MSAA 要给 offscreen target 加一张 4x 多重采样纹理 + resolve pass，
    ///   且 `glyphon` 的 `TextRenderer` 也得同步改 `MultisampleState`，
    ///   文字层与中间纹理（`blit_rotated_text`）要一起动 —— 为 4 Px 的环不值得。
    /// - 着色器 SDF 要给顶点加圆心/半径/角度属性并改 `PRIMITIVES`，
    ///   同样牵动管线布局。
    /// - 羽化是**纯 CPU 侧顶点**：每个顶点本来就有 `color`，让内外沿那一圈顶点的
    ///   预乘 alpha 为 0，GPU 线性插值自然得到 1 Px 的覆盖率渐变。零管线改动。
    ///
    /// # 渐变带放在**环内**
    ///
    /// 羽化带向环内收缩（`inner` 与 `outer` 本身覆盖率 0），所以环的**外沿仍然
    /// 严格等于封面块边缘** —— 不往外多画半个像素，`ring_geometry_sits_between_disc_and_edge`
    /// 钉的「环在封面块内」这条不变，2 Px 的封面-频谱缝也不会被吃掉。
    pub const ARC_FEATHER_PX: f32 = 1.0;

    pub fn push_arc(
        &mut self,
        center: (f32, f32),
        radius: f32,
        thickness: f32,
        from_deg: f32,
        to_deg: f32,
        color: Rgba8,
    ) {
        if color.a == 0 || radius <= 0.0 || thickness <= 0.0 {
            return;
        }
        let sweep = to_deg - from_deg;
        if !sweep.is_finite() || sweep.abs() < 0.01 {
            return;
        }
        let inner = (radius - thickness / 2.0).max(0.0);
        let outer = radius + thickness / 2.0;
        // 4° 一段；整圈（≥360°）至少 90 段，保证首尾闭合处不留缝。
        let steps = ((sweep.abs() / 4.0).ceil() as usize).max(2);
        let step = sweep / steps as f32;
        let (cx, cy) = center;
        let col = premultiplied_f32(color);
        // 羽化宽度按环厚对半夹住：厚度 ≤ 2 Px 时没有实心核心，两侧渐变直接在
        // 中心线相遇（中间那圈四边形退化成零面积，不产生像素，视觉上是「一条软线」）。
        let feather = Self::ARC_FEATHER_PX.min(thickness / 2.0);
        // 0° = 正上方、顺时针为正：x = sin(θ)、y = −cos(θ)。
        // 用屏幕坐标（y 向下），所以「顺时针」在视觉上就是角度递增。
        let at = |deg: f32, r: f32| -> (f32, f32) {
            let rad = deg.to_radians();
            (cx + r * rad.sin(), cy - r * rad.cos())
        };
        // 四条半径与各自的覆盖率（0 = 边缘，1 = 实心）。相邻两条之间构成一个
        // 四边形，GPU 按顶点色线性插值 ⇒ 1 Px 的线性覆盖率渐变 = 解析抗锯齿。
        let band: [(f32, f32); 4] = [
            (inner, 0.0),
            (inner + feather, 1.0),
            (outer - feather, 1.0),
            (outer, 0.0),
        ];
        for i in 0..steps {
            let a0 = from_deg + step * i as f32;
            let a1 = a0 + step;
            // 三圈四边形：内羽化 / 实心核心 / 外羽化。
            for w in 0..3 {
                let (r0, k0) = band[w];
                let (r1, k1) = band[w + 1];
                let (i0, o0) = (at(a0, r0), at(a0, r1));
                let (i1, o1) = (at(a1, r0), at(a1, r1));
                let (i0n, o0n) = (self.to_ndc(i0.0, i0.1), self.to_ndc(o0.0, o0.1));
                let (i1n, o1n) = (self.to_ndc(i1.0, i1.1), self.to_ndc(o1.0, o1.1));
                let c0 = Self::scale_premultiplied(col, k0);
                let c1 = Self::scale_premultiplied(col, k1);
                // 每段两个三角形，绕向与 `push_rect` 保持一致（bl→tr 的顺序），
                // 这样即使将来开背面剔除也不会整段消失。
                self.vertices.push(GpuVertex::solid(i0n, c0));
                self.vertices.push(GpuVertex::solid(o0n, c1));
                self.vertices.push(GpuVertex::solid(i1n, c0));

                self.vertices.push(GpuVertex::solid(i1n, c0));
                self.vertices.push(GpuVertex::solid(o0n, c1));
                self.vertices.push(GpuVertex::solid(o1n, c1));
            }
        }
    }

    /// 画一个**实心圆盘**（带 1Px 羽化边），用于暂停 scrim 这类圆形遮罩。
    ///
    /// 实现为 [`Self::push_arc`] 的特例：中心线半径 `R/2`、径向厚度 `R` ⇒
    /// 环带覆盖 `[0, R]`，即整个实心圆。羽化宽度由 `push_arc` 统一取
    /// `ARC_FEATHER_PX.min(thickness/2)`，与进度环同一套抗锯齿语义。
    ///
    /// # 为什么单独给一个方法
    ///
    /// 圆是旋转不变的，所以暂停遮罩不必跟着封面旋转；用一个语义明确的名字，
    /// 调用方就不会误以为要传 `spin_deg`。退化输入（半径 ≤ 0 / 非有限 / 全透明）
    /// 静默不画，与 `push_arc` 一致。
    pub fn push_disc(&mut self, center: (f32, f32), radius: f32, color: Rgba8) {
        if color.a == 0 || !radius.is_finite() || radius <= 0.0 {
            return;
        }
        self.push_arc(center, radius / 2.0, radius, 0.0, 360.0, color);
    }

    /// 画一圈 1 Px 的描边（调试与像素验收用）。
    pub fn push_frame_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: Rgba8) {
        if w <= 0 || h <= 0 {
            return;
        }
        self.push_rect(x, y, w, 1, color);
        self.push_rect(x, y + h - 1, w, 1, color);
        self.push_rect(x, y, 1, h, color);
        self.push_rect(x + w - 1, y, 1, h, color);
    }

    /// 把一根频谱柱画成一个矩形。`levels` 为 0 时不画（视觉上不产生空柱边框）。
    pub fn push_bar(&mut self, x: i32, y: i32, w: i32, h: i32, level: f32, color: Rgba8) {
        let clamped = level.clamp(0.0, 1.0);
        if clamped <= 0.0 || w <= 0 || h <= 0 {
            return;
        }
        let filled = ((h as f32) * clamped).round().max(1.0) as i32;
        // 从底部往上长（水平任务栏）；竖排时布局给的矩形本身已经是转置的，
        // 这里只按「靠矩形下边」生长，视觉上四向都正确。
        self.push_rect(x, y + h - filled, w, filled, color);
    }

    /// 画一根**只圆「自由端」**的柱，自由端由 `end` 指定。
    ///
    /// # 为什么不复用 [`push_bar_rounded`](Self::push_bar_rounded)
    ///
    /// 那个写死了「从下往上长、圆顶端」，只适用于横排任务栏。而**竖排任务栏里
    /// 频谱柱是横向生长的**（从左往右），自由端在右侧 —— 圆错端会让柱看起来
    /// 没贴住基线。朝向由调用方（`draw_bars`）决定，渲染层不猜。
    ///
    /// # 为什么入参是 `Rect` 而不是四个整数
    ///
    /// 与同层的 [`push_image`](Self::push_image) / [`push_progress`](Self::push_progress)
    /// 一致（几何图元一律收 `Rect`），且把参数从 7 个压到 4 个 ——
    /// clippy 的 `too_many_arguments` 上限正是 7。
    ///
    /// `radius <= 1` 同样退化成 `push_rect`。
    pub fn push_bar_rounded_at(&mut self, r: Rect, color: Rgba8, radius: i32, end: BarEnd) {
        if r.w <= 0 || r.h <= 0 || color.a == 0 {
            return;
        }
        let rad = Self::clamp_radius(radius, r.w, r.h);
        if rad <= 1 {
            return self.push_rect(r.x, r.y, r.w, r.h, color);
        }
        self.push_rounded_path(r, rad, end.corners(), color);
    }

    /// 画一个**圆角矩形**（轴对齐，像素坐标）。
    ///
    /// `radius` 夹到 `min(w, h) / 2`（超过就是胶囊，再大无意义，且会把顶点推到
    /// 矩形外面去）。`radius <= 1` 时**完全退化成 [`push_rect`](Self::push_rect)**：
    /// 1 px 圆角肉眼看不出来，不值得为它多花三十个顶点。
    ///
    /// # 实现：中心三角扇，零管线改动
    ///
    /// 只发实心三角形（`GpuVertex::solid`），圆角靠**多边形逼近** ——
    /// 不改着色器、不加顶点属性、不上 MSAA。代价是顶点数上升，见 [`Self::rounded_corner_segments`]。
    ///
    /// 圆角矩形是凸的，所以「边界点序列 + 从中心扇出」这个最朴素的三角化就够用，
    /// 不需要 ear-clipping。
    pub fn push_round_rect(&mut self, r: Rect, radius: i32, color: Rgba8) {
        if r.w <= 0 || r.h <= 0 || color.a == 0 {
            return;
        }
        let rad = Self::clamp_radius(radius, r.w, r.h);
        if rad <= 1 {
            return self.push_rect(r.x, r.y, r.w, r.h, color);
        }
        self.push_rounded_path(r, rad, Corners::ALL, color);
    }

    /// v2.1 B4 §3.5：浮点边界版的圆角矩形（悬停上浮的封面压暗/暂停遮罩跟随亚像素位置）。
    pub fn push_round_rect_f32(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, radius: f32, color: Rgba8) {
        if !(x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite())
            || x1 <= x0
            || y1 <= y0
            || color.a == 0
        {
            return;
        }
        let w = x1 - x0;
        let h = y1 - y0;
        let rad = if radius.is_finite() {
            radius.clamp(0.0, w.min(h) / 2.0)
        } else {
            0.0
        };
        if rad <= 1.0 {
            let c = premultiplied_f32(color);
            let tl = self.to_ndc(x0, y0);
            let tr = self.to_ndc(x1, y0);
            let bl = self.to_ndc(x0, y1);
            let br = self.to_ndc(x1, y1);
            self.vertices.push(GpuVertex::solid(tl, c));
            self.vertices.push(GpuVertex::solid(bl, c));
            self.vertices.push(GpuVertex::solid(tr, c));
            self.vertices.push(GpuVertex::solid(tr, c));
            self.vertices.push(GpuVertex::solid(bl, c));
            self.vertices.push(GpuVertex::solid(br, c));
            return;
        }
        self.push_rounded_path_f32((x0, y0, x1, y1), rad, Corners::ALL, color);
    }

    /// 半径夹取：`0..=min(w,h)/2`。负数按 0。
    fn clamp_radius(radius: i32, w: i32, h: i32) -> i32 {
        if radius <= 0 {
            return 0;
        }
        radius.min(w.min(h) / 2).max(0)
    }

    /// 圆角矩形三角化的内部实现。
    ///
    /// `round` 依次是 `[左上, 右上, 右下, 左下]` 四个角要不要圆。
    /// 不圆的角直接取尖角点 —— 这样「只圆一端」和「四端都圆」共用一条路径，
    /// 不必写两份边界生成逻辑。
    fn push_rounded_path(&mut self, rect: Rect, r: i32, round: Corners, color: Rgba8) {
        self.push_rounded_path_f32(
            (
                rect.x as f32,
                rect.y as f32,
                (rect.x + rect.w) as f32,
                (rect.y + rect.h) as f32,
            ),
            r as f32,
            round,
            color,
        );
    }

    /// 浮点边界版的圆角路径三角化（`push_round_rect` / `push_round_rect_f32` 共用）。
    fn push_rounded_path_f32(&mut self, bounds: (f32, f32, f32, f32), rf: f32, round: Corners, color: Rgba8) {
        let (x0, y0, x1, y1) = bounds;
        let segs = if rf <= 3.0 { 2 } else { 3 };

        // 每个角一项：(尖角点, 弧心, 起始角)。角度按屏幕坐标系（y 向下），
        // 从 180° 起顺时针绕一圈：左 → 上 → 右 → 下。
        //
        // 具名类型：裸写 `[((f32,f32),(f32,f32),f32); 4]` 读不出三元组各是什么，
        // clippy 也会报 `complex_type`。
        let corners: [Corner; 4] = [
            ((x0, y0), (x0 + rf, y0 + rf), 180.0), // 左上
            ((x1, y0), (x1 - rf, y0 + rf), 270.0), // 右上
            ((x1, y1), (x1 - rf, y1 - rf), 0.0),   // 右下
            ((x0, y1), (x0 + rf, y1 - rf), 90.0),  // 左下
        ];

        let mut pts: Vec<(f32, f32)> = Vec::with_capacity(4 * (segs + 1));
        for (i, (sharp, center, a0)) in corners.iter().enumerate() {
            if !round.0[i] {
                pts.push(*sharp);
                continue;
            }
            // 弧从 a0 扫到 a0+90，含两端（端点即与直边的切点）。
            for s in 0..=segs {
                let a = (a0 + 90.0 * s as f32 / segs as f32).to_radians();
                pts.push((center.0 + rf * a.cos(), center.1 + rf * a.sin()));
            }
        }

        let c = premultiplied_f32(color);
        let center = self.to_ndc((x0 + x1) / 2.0, (y0 + y1) / 2.0);
        // 凸多边形 ⇒ 从中心扇出即可。最后一个点要接回第一个点。
        let n = pts.len();
        for i in 0..n {
            let a = self.to_ndc(pts[i].0, pts[i].1);
            let b = self.to_ndc(pts[(i + 1) % n].0, pts[(i + 1) % n].1);
            self.vertices.push(GpuVertex::solid(center, c));
            self.vertices.push(GpuVertex::solid(a, c));
            self.vertices.push(GpuVertex::solid(b, c));
        }
    }

    /// 画进度条的填充部分（沿矩形长边，从「靠近物理边界」那一侧开始长）。
    ///
    /// `fraction` 是 0..=1 的进度；`from_far_end == false` 表示从矩形起点端开始填
    /// （左 / 上），`true` 表示从末端填（右 / 下）。
    ///
    /// 为什么不用 `push_bar`：进度条的填充厚度是整个矩形、长度按比例，
    /// 而频谱柱是长度占满、高度按比例——两者正交，混用会画错。
    pub fn push_progress(&mut self, r: Rect, fraction: f32, from_far_end: bool, color: Rgba8) {
        let f = fraction.clamp(0.0, 1.0);
        if f <= 0.0 || r.is_empty() {
            return;
        }
        let horiz = r.w >= r.h;
        let span = if horiz { r.w } else { r.h };
        let filled = ((span as f32) * f).round().max(1.0) as i32;
        let filled = filled.min(span);
        if horiz {
            let x = if from_far_end { r.x + r.w - filled } else { r.x };
            self.push_rect(x, r.y, filled, r.h, color);
        } else {
            let y = if from_far_end { r.y + r.h - filled } else { r.y };
            self.push_rect(r.x, y, r.w, filled, color);
        }
    }

    /// 画一个**实心三角形**（任意三个像素坐标点）。
    ///
    /// 用于播放/上一首/下一首图标：M5 阶段还没有文字与矢量图标（glyphon 在 M7），
    /// 用三角形 + 矩形就能拼出可辨认的三个按钮，且完全走同一条 GPU 管线
    /// （一次 `draw` 调用画完，不额外建 pipeline）。
    pub fn push_triangle(&mut self, a: (i32, i32), b: (i32, i32), c: (i32, i32), color: Rgba8) {
        self.push_triangle_f32(
            (a.0 as f32, a.1 as f32),
            (b.0 as f32, b.1 as f32),
            (c.0 as f32, c.1 as f32),
            color,
        );
    }

    /// 画一个**实心三角形**（子像素精度，顶点为 f32 屏幕坐标）。
    ///
    /// 与 [`Self::push_triangle`] 的唯一区别是不把顶点量化到整数像素。频谱 crest
    /// 由 Catmull-Rom 插值得出，是连续量；若 `.round()` 到整数像素，边缘会出现
    /// 1px 台阶（用户 2026-12-14「频谱曲线不丝滑」）。子像素顶点让曲线保持连续。
    ///
    /// `to_ndc` 本就收 f32，这里只是把量化步骤去掉；仍是同一条管线、每三角 3 顶点。
    pub fn push_triangle_f32(&mut self, a: (f32, f32), b: (f32, f32), c: (f32, f32), color: Rgba8) {
        self.push_triangle_f32_alpha(a, b, c, color, [1.0, 1.0, 1.0]);
    }

    /// 画一个**逐顶点 alpha** 的三角形（子像素精度）。
    ///
    /// 三个顶点各带一个 alpha 乘数 `m`（0..=1），顶点颜色 = `premultiplied_f32(color) * m`。
    /// GPU 会在三角形内线性插值 alpha —— 这就是「几何羽化抗锯齿」：让一条边从满
    /// alpha 渐降到 0（1px 带宽），避免 1x 管线下硬切的锯齿台阶。
    ///
    /// 与 MSAA 相比不需要多重采样纹理与 resolve pass（项目首帧预算 AC-NF4.3 吃不起）；
    /// 与纹理软边相比不占纹理通道。用于频谱 crest 自由边（用户 2026-12-15「毛刺」）。
    pub fn push_triangle_f32_alpha(
        &mut self,
        a: (f32, f32),
        b: (f32, f32),
        c: (f32, f32),
        color: Rgba8,
        alphas: [f32; 3],
    ) {
        if color.a == 0 {
            return;
        }
        // P2-25：与 `push_triangle_f32_premul` 一致，拒绝非有限 alpha/坐标
        // （NaN 经 clamp 仍是 NaN，会污染 GPU 顶点缓冲）。
        if !a.0.is_finite()
            || !a.1.is_finite()
            || !b.0.is_finite()
            || !b.1.is_finite()
            || !c.0.is_finite()
            || !c.1.is_finite()
            || !alphas.iter().all(|v| v.is_finite())
        {
            return;
        }
        let base = premultiplied_f32(color);
        for (p, m) in [(a, alphas[0]), (b, alphas[1]), (c, alphas[2])] {
            let m = m.clamp(0.0, 1.0);
            let col = [base[0] * m, base[1] * m, base[2] * m, base[3] * m];
            let ndc = self.to_ndc(p.0, p.1);
            self.vertices.push(GpuVertex::solid(ndc, col));
        }
    }

    /// 批次 5：画一个**逐顶点 RGBA8 颜色**的三角形（子像素精度）。
    ///
    /// 用于柔光椭圆、底边声波的渐变条带/辉光这类「同一图元内颜色也在变」的网格：
    /// 颜色按管线约定在 CPU 侧预乘，GPU 在三角形内线性插值（预乘空间里插值正是
    /// 正确的半透明渐变）。三个点必须都是有限值，否则整颗三角形丢弃。
    pub fn push_triangle_rgba(&mut self, a: (f32, f32), b: (f32, f32), c: (f32, f32), colors: [Rgba8; 3]) {
        self.push_triangle_f32_premul(a, b, c, colors.map(premultiplied_f32));
    }

    /// 批次 5：画一个**逐顶点预乘 RGBA（0..=1）**的三角形（子像素精度）。
    ///
    /// `colors[i]` 是已预乘的非线性空间线性插值色（`[r*a, g*a, b*a, a]`）。任何非有限
    /// 分量都夹取/丢弃：坐标或颜色非有限时整颗三角形不画，绝不把 NaN 送进 GPU。
    pub fn push_triangle_f32_premul(&mut self, a: (f32, f32), b: (f32, f32), c: (f32, f32), colors: [[f32; 4]; 3]) {
        let coords = [a, b, c];
        if !coords.iter().all(|p| p.0.is_finite() && p.1.is_finite()) {
            return;
        }
        if !colors.iter().all(|col| col.iter().all(|v| v.is_finite())) {
            return;
        }
        for (p, col) in coords.into_iter().zip(colors) {
            let col = [
                col[0].clamp(0.0, 1.0),
                col[1].clamp(0.0, 1.0),
                col[2].clamp(0.0, 1.0),
                col[3].clamp(0.0, 1.0),
            ];
            let ndc = self.to_ndc(p.0, p.1);
            self.vertices.push(GpuVertex::solid(ndc, col));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vertex_count(s: &Scene) -> usize {
        s.vertices.len()
    }

    /// 顶点还原成像素坐标（`to_ndc` 的逆）。
    fn px(s: &Scene, v: &GpuVertex) -> (f32, f32) {
        (
            (v.ndc[0] + 1.0) / 2.0 * s.width as f32,
            (1.0 - v.ndc[1]) / 2.0 * s.height as f32,
        )
    }

    /// `push_image_rotated` 在 0° 时必须与 `push_image` **逐顶点、逐 UV** 相同。
    ///
    /// # 这条测试守的是什么（以及它**不**守什么）
    ///
    /// 圆盘暂停在 0°（位置 0 s）时会走 0° 路径。若两条路径的顶点顺序或 UV 不同，
    /// 那个瞬间封面会闪一下（顺序不同 ⇒ 三角形绕向不同 ⇒ 混合结果不同）。
    ///
    /// **它不守「0° 短路」本身**：把 `degrees != 0.0` 的短路删掉，
    /// `sin(0)=0, cos(0)=1` 让旋转矩阵退化成单位阵，结果逐位相同 ——
    /// 实测删掉短路这条测试仍然全绿。那条短路只省一次三角函数，不是正确性条件。
    /// 留在代码里是为了让热点路径（每帧一次）少两个 `to_radians/sin/cos` 调用。
    #[test]
    fn rotated_image_at_zero_degrees_equals_plain_image() {
        let r = Rect::from_xywh(5, 5, 40, 40);
        let mut a = Scene::new(48, 480);
        a.push_image(r, Rgba8::WHITE);
        let mut b = Scene::new(48, 480);
        b.push_image_rotated(r, Rgba8::WHITE, 0.0);
        assert_eq!(a.vertices.len(), b.vertices.len());
        for (x, y) in a.vertices.iter().zip(b.vertices.iter()) {
            assert_eq!(x, y, "0° 时两条路径必须逐顶点一致");
        }
    }

    /// 旋转 90° 之后重心仍在原矩形中心（刚体旋转不移动中心）。
    #[test]
    fn rotated_image_keeps_center() {
        let r = Rect::from_xywh(5, 5, 40, 40);
        let mut s = Scene::new(48, 480);
        s.push_image_rotated(r, Rgba8::WHITE, 90.0);
        assert_eq!(s.vertices.len(), 6);
        let pts: Vec<(f32, f32)> = s.vertices.iter().map(|v| px(&s, v)).collect();
        // 6 个顶点 = 2 个三角形，其中 bl 与 tr 各出现两次 ⇒ 去重后 4 个角点。
        let mut uniq: Vec<(f32, f32)> = Vec::new();
        for p in &pts {
            if !uniq.iter().any(|q| (q.0 - p.0).abs() < 0.5 && (q.1 - p.1).abs() < 0.5) {
                uniq.push(*p);
            }
        }
        assert_eq!(uniq.len(), 4, "应有 4 个不同角点，实际 {uniq:?}");
        let cx = uniq.iter().map(|p| p.0).sum::<f32>() / 4.0;
        let cy = uniq.iter().map(|p| p.1).sum::<f32>() / 4.0;
        assert!(
            (cx - 25.0).abs() < 0.01 && (cy - 25.0).abs() < 0.01,
            "旋转后重心 ({cx}, {cy}) 应仍在原中心 (25, 25)"
        );
    }

    /// 旋转 90° 后，原始左上角应落到**右上角** —— 方向必须是顺时针。
    ///
    /// # 为什么必须验方向而不只是验中心
    ///
    /// 中心不变、边长不变，顺时针和逆时针都满足 —— 但圆盘转错方向就是一整圈
    /// 白转。判据取「某个角点的像」，且与 `rotation_deg = 90` 的约定一致
    /// （左侧任务栏顺时针，见 `shader::ROTATE_BLIT` 的注释）。
    ///
    /// # 顺时针在屏幕坐标（y 向下）里长什么样
    ///
    /// 表盘 12 点在上、3 点在右。10:30 位置（左上）顺时针转 90° 到 1:30（右上）。
    /// 所以「左上 → 右上」是顺时针，**不是**「左上 → 左下」。
    /// 这条测试第一次写反了断言（期望 (5,45)），实现给出的 (45,5) 才是对的 ——
    /// 留在注释里提醒后来人：屏幕 y 向下不会让旋转方向反过来。
    #[test]
    fn rotated_image_turns_clockwise() {
        let r = Rect::from_xywh(5, 5, 40, 40);
        let mut s = Scene::new(48, 480);
        s.push_image_rotated(r, Rgba8::WHITE, 90.0);
        // 第一个顶点是原始左上角 (5,5) 的像。顺时针 90° 绕 (25,25)：
        // 相对中心的 (-20,-20) 转成 (+20,-20) ⇒ (45, 5) = 右上角。
        let (x, y) = px(&s, &s.vertices[0]);
        assert!(
            (x - r.right() as f32).abs() < 0.6 && (y - r.y as f32).abs() < 0.6,
            "左上角顺时针 90° 应落到右上角 ({}, {}), 实际 ({x}, {y}) —— 方向反了",
            r.right(),
            r.y
        );
        // 反向再加一条锚点：把整个矩形转 180° 后，左上角应落到右下角。
        // 只看 90° 的话，把 sin 的符号写反仍然可能让某一角凑巧对上。
        let mut s2 = Scene::new(48, 480);
        s2.push_image_rotated(r, Rgba8::WHITE, 180.0);
        let (x2, y2) = px(&s2, &s2.vertices[0]);
        assert!(
            (x2 - r.right() as f32).abs() < 0.6 && (y2 - r.bottom() as f32).abs() < 0.6,
            "转 180° 左上角应落到右下角, 实际 ({x2}, {y2})"
        );
    }

    /// `push_arc`：顶点数 = 段数 × 3 圈 × 6，且每个顶点到圆心的距离都落在环带内。
    #[test]
    fn arc_covers_requested_sweep() {
        let mut s = Scene::new(48, 480);
        let (cx, cy, r, t) = (24.0f32, 24.0f32, 22.0f32, 4.0f32);
        s.push_arc((cx, cy), r, t, 0.0, 90.0, Rgba8::WHITE);
        // 90° / 4° = 22.5 ⇒ ceil = 23 段；每段 3 圈四边形（内羽化 / 实心 / 外羽化）
        // × 6 顶点 = 18 顶点 ⇒ 414。
        let steps = ((90.0f32 / 4.0).ceil() as usize).max(2);
        assert_eq!(s.vertices.len(), steps * 18, "90° 应有 {steps} 段 × 3 圈 × 6 顶点");
        let inner = r - t / 2.0;
        let outer = r + t / 2.0;
        let (mut dmin, mut dmax) = (f32::MAX, f32::MIN);
        for v in &s.vertices {
            let (x, y) = px(&s, v);
            let d = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
            assert!(
                d >= inner - 0.05 && d <= outer + 0.05,
                "顶点距圆心 {d}，应严格落在 [{inner}, {outer}] 内"
            );
            dmin = dmin.min(d);
            dmax = dmax.max(d);
        }
        // # 只查「都在带内」是不够的（会漏掉「内沿写错成 radius」这类 bug）
        //
        // 把 `inner` 写成 `radius` 时，所有顶点仍然落在 [radius, outer] 内，
        // 上面那个 `d >= inner` 永远成立 —— 实测这条测试**没红**。
        // 所以必须再查两端都真的被用满：有顶点贴内沿、也有顶点贴外沿。
        // 否则画出来是个半宽的环（看起来像「环变成了细线」），而测试全绿。
        assert!(
            (dmin - inner).abs() < 0.05,
            "没有顶点贴到内沿 {inner}（最近的是 {dmin}）—— 内半径算错了"
        );
        assert!(
            (dmax - outer).abs() < 0.05,
            "没有顶点贴到外沿 {outer}（最远的是 {dmax}）—— 外半径算错了"
        );
    }

    /// 整圈的首尾必须闭合：最后一段的终点角 = 起始角 + 360（不是 356）。
    ///
    /// 这条挡的是「段数取整导致少画半格」——`steps` 算成 `floor` 时，
    /// 整圈会剩下最后 4° 的缺口，在 4 Px 细环上是个明显的断点。
    #[test]
    fn arc_full_circle_is_closed() {
        let mut s = Scene::new(48, 480);
        let (cx, cy, r, t) = (24.0f32, 24.0f32, 22.0f32, 4.0f32);
        s.push_arc((cx, cy), r, t, 0.0, 360.0, Rgba8::WHITE);
        assert_eq!(s.vertices.len(), 90 * 18, "整圈应有 90 段 × 3 圈 × 6 顶点");
        // 最后一段的第二个顶点是外沿终点：应在 0° 方向（正上方）附近，
        // 也就是 (cx, cy - outer)。
        let last_two = &s.vertices[s.vertices.len() - 2..];
        let mut best = f32::MAX;
        for v in last_two {
            let (x, y) = px(&s, v);
            let d = ((x - cx).powi(2) + (y - (cy - (r + t / 2.0))).powi(2)).sqrt();
            best = best.min(d);
        }
        assert!(
            best < 0.6,
            "整圈末段的终点离 (cx, cy−outer) 有 {best} px —— 首尾没闭合（少画了一段）"
        );
    }

    // ---------- 环的解析抗锯齿（真机缺陷修复） ----------

    /// **核心**：内外沿那一圈顶点的 alpha 必须为 0，实心核心必须为满 alpha。
    ///
    /// # 这条在防什么
    ///
    /// 用户 2026-12-10 真机反馈「进度条分辨率很低、都是毛刺」。取证显示环外沿
    /// alpha 从 1 直接跳到 251（硬边光栅化）。修法是让边缘顶点 alpha=0、
    /// 靠 GPU 线性插值得到 1 Px 渐变。
    ///
    /// 若边缘顶点没降到 0（例如误写成「边缘也用满色」），环会**退回硬边** ——
    /// 而且顶点数、几何、颜色全对，肉眼只在真机上看得出毛刺，单测全绿。
    #[test]
    fn arc_edges_are_fully_transparent_and_core_is_opaque() {
        let mut s = Scene::new(48, 480);
        let (cx, cy, r, t) = (24.0f32, 24.0f32, 22.0f32, 4.0f32);
        s.push_arc((cx, cy), r, t, 0.0, 90.0, Rgba8::WHITE);
        let inner = r - t / 2.0;
        let outer = r + t / 2.0;

        for v in &s.vertices {
            let (x, y) = px(&s, v);
            let d = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
            let a = v.color[3];
            if (d - inner).abs() < 0.05 || (d - outer).abs() < 0.05 {
                assert!(
                    a.abs() < 1e-6,
                    "内外沿（距圆心 {d:.3}）的 alpha 必须是 0，实际 {a} —— 环会退回硬边毛刺"
                );
            } else {
                assert!(
                    (a - 1.0).abs() < 1e-6,
                    "实心核心（距圆心 {d:.3}）的 alpha 必须是 1，实际 {a} —— 环会变淡"
                );
            }
        }
    }

    /// 羽化带必须**向环内收缩**：外沿不能越过 `outer`，内沿不能越过 `inner`。
    ///
    /// 往环外多画半个像素会吃掉封面-频谱之间那 2 Px 的缝，
    /// 也会让 `ring_geometry_sits_between_disc_and_edge` 钉的「环在封面块内」失效。
    #[test]
    fn arc_feather_stays_inside_the_ring_band() {
        let mut s = Scene::new(48, 480);
        let (cx, cy, r, t) = (24.0f32, 24.0f32, 22.0f32, 4.0f32);
        s.push_arc((cx, cy), r, t, 0.0, 360.0, Rgba8::WHITE);
        let inner = r - t / 2.0;
        let outer = r + t / 2.0;
        for v in &s.vertices {
            let (x, y) = px(&s, v);
            let d = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
            assert!(
                d >= inner - 0.05 && d <= outer + 0.05,
                "顶点距圆心 {d:.3} 越出环带 [{inner}, {outer}] —— 羽化带跑到环外面去了"
            );
        }
    }

    /// 薄环（厚度 ≤ 2 Px）不能 panic，且羽化带**不得越出环带**。
    ///
    /// # 为什么必须查「越界」而不只是「不 panic」
    ///
    /// 第一版只断言「有顶点 + 值有限」，证伪时把 `feather` 的对半夹取去掉
    /// **测试照样全绿** —— 羽化带早已跑到环外面（越界），但没有断言看得见它。
    /// 薄环上越界会直接吃掉相邻元素的位置（环外多画半个像素）。
    #[test]
    fn arc_feather_clamps_on_thin_rings() {
        for t in [0.5f32, 1.0, 2.0] {
            let mut s = Scene::new(48, 480);
            let (cx, cy, r) = (24.0f32, 24.0f32, 22.0f32);
            s.push_arc((cx, cy), r, t, 0.0, 360.0, Rgba8::WHITE);
            assert!(!s.vertices.is_empty(), "厚度 {t} 不该被吞掉");
            let inner = r - t / 2.0;
            let outer = r + t / 2.0;
            for v in &s.vertices {
                let (x, y) = px(&s, v);
                let d = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
                assert!(
                    d.is_finite() && v.color[3].is_finite(),
                    "厚度 {t} 产生了非有限值（d={d}, a={}）",
                    v.color[3]
                );
                assert!(
                    d >= inner - 0.05 && d <= outer + 0.05,
                    "厚度 {t}：顶点距圆心 {d:.3} 越出环带 [{inner}, {outer}] —— 羽化带没被夹住"
                );
            }
        }
    }

    /// 实心圆盘必须覆盖从圆心到半径的整块区域（暂停 scrim 的核心判据）。
    ///
    /// 证伪锚点：把 `push_disc` 改成只画一个细环（`push_arc(center, r, 4.0, ..)`）
    /// 时，扇出顶点不再落在圆心 → 本测试红。
    #[test]
    fn disc_covers_center_to_edge() {
        let mut s = Scene::new(48, 48);
        let (cx, cy, r) = (24.0f32, 24.0f32, 20.0f32);
        s.push_disc((cx, cy), r, Rgba8::WHITE);
        assert!(s.vertices.len() >= 6, "圆盘该产生扇出顶点");
        // 圆心必须有实心顶点（r=0 的内圈），且存在距圆心 ≈r 的外沿顶点。
        let mut has_center = false;
        let mut max_d = 0.0f32;
        for v in &s.vertices {
            let (x, y) = px(&s, v);
            let d = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
            if d < 0.05 {
                has_center = true;
            }
            max_d = max_d.max(d);
        }
        assert!(has_center, "圆盘中心没有顶点 —— 画成了空心环，scrim 不会变暗");
        assert!((max_d - r).abs() < 0.1, "圆盘外沿 {max_d} != 半径 {r}");
    }

    /// 圆盘颜色必须保持传入的 alpha（scrim 的压暗强度），不能被吞掉。
    #[test]
    fn disc_keeps_scrim_alpha() {
        let mut s = Scene::new(48, 48);
        let scrim = Rgba8::rgba(0, 0, 0, 60);
        s.push_disc((24.0, 24.0), 20.0, scrim);
        // 预乘后 alpha = 60/255；扇出顶点里核心那些应保留这个值。
        let expect = 60.0 / 255.0;
        assert!(
            s.vertices.iter().any(|v| (v.color[3] - expect).abs() < 1e-3),
            "没有顶点保留 scrim alpha {expect} —— 遮罩浓度丢了"
        );
    }

    /// 退化输入（半径 0 / 负 / 全透明）不产生顶点。
    #[test]
    fn disc_rejects_degenerate_input() {
        let mut s = Scene::new(48, 48);
        s.push_disc((24.0, 24.0), 0.0, Rgba8::WHITE);
        s.push_disc((24.0, 24.0), -5.0, Rgba8::WHITE);
        s.push_disc((24.0, 24.0), 20.0, Rgba8::rgba(0, 0, 0, 0));
        s.push_disc((24.0, 24.0), f32::NAN, Rgba8::WHITE);
        assert!(s.vertices.is_empty(), "退化圆盘不该产生顶点");
    }

    /// 预乘颜色按覆盖率缩放：整体乘标量，**不反预乘**。
    ///
    /// 若实现里先反预乘再乘回去，半透明处会偏亮（预乘语义被破坏）。
    #[test]
    fn scale_premultiplied_scales_all_channels() {
        // 预乘后的 (0.5, 0.25, 0.1, 0.5)
        let c = [0.5f32, 0.25, 0.1, 0.5];
        let half = Scene::scale_premultiplied(c, 0.5);
        assert!((half[0] - 0.25).abs() < 1e-6);
        assert!((half[1] - 0.125).abs() < 1e-6);
        assert!((half[2] - 0.05).abs() < 1e-6);
        assert!((half[3] - 0.25).abs() < 1e-6, "alpha 也要一起缩");
        let zero = Scene::scale_premultiplied(c, 0.0);
        assert_eq!(zero, [0.0; 4], "覆盖率 0 必须是全透明");
    }

    /// 零宽度 / 非有限角 / 空颜色都必须静默不画，不得 panic。
    #[test]
    fn arc_and_rotated_image_reject_degenerate_input() {
        let mut s = Scene::new(48, 480);
        s.push_arc((24.0, 24.0), 0.0, 4.0, 0.0, 90.0, Rgba8::WHITE);
        s.push_arc((24.0, 24.0), 22.0, 0.0, 0.0, 90.0, Rgba8::WHITE);
        s.push_arc((24.0, 24.0), 22.0, 4.0, f32::NAN, 90.0, Rgba8::WHITE);
        s.push_arc((24.0, 24.0), 22.0, 4.0, 30.0, 30.0, Rgba8::WHITE);
        s.push_arc((24.0, 24.0), 22.0, 4.0, 0.0, 90.0, Rgba8::rgba(0, 0, 0, 0));
        assert!(s.vertices.is_empty(), "退化输入不该产生任何顶点");

        s.push_image_rotated(Rect::from_xywh(0, 0, 0, 40), Rgba8::WHITE, 45.0);
        s.push_image_rotated(Rect::from_xywh(0, 0, 40, 40), Rgba8::rgba(0, 0, 0, 0), 45.0);
        assert!(s.vertices.is_empty(), "退化输入不该产生任何顶点");
    }

    #[test]
    fn rect_pushes_two_triangles() {
        let mut s = Scene::new(100, 50);
        s.push_rect(0, 0, 10, 10, Rgba8::WHITE);
        assert_eq!(vertex_count(&s), 6);
    }

    #[test]
    fn zero_or_negative_size_is_ignored() {
        let mut s = Scene::new(100, 50);
        s.push_rect(0, 0, 0, 10, Rgba8::WHITE);
        s.push_rect(0, 0, 10, -1, Rgba8::WHITE);
        assert!(s.vertices.is_empty());
    }

    #[test]
    fn fully_transparent_is_ignored() {
        let mut s = Scene::new(100, 50);
        s.push_rect(0, 0, 10, 10, Rgba8::rgba(255, 0, 0, 0));
        assert!(s.vertices.is_empty());
    }

    #[test]
    fn ndc_maps_corners() {
        let s = Scene::new(100, 50);
        // 左上角 -> NDC (-1, +1)
        let tl = s.to_ndc(0.0, 0.0);
        assert_eq!(tl, [-1.0, 1.0]);
        // 右下角 -> NDC (+1, -1)
        let br = s.to_ndc(100.0, 50.0);
        assert_eq!(br, [1.0, -1.0]);
        // 中心 -> (0,0)
        let mid = s.to_ndc(50.0, 25.0);
        assert!(mid[0].abs() < 1e-6 && mid[1].abs() < 1e-6);
    }

    #[test]
    fn zero_size_scene_does_not_produce_nan() {
        let s = Scene::new(0, 0);
        let p = s.to_ndc(10.0, 10.0);
        assert!(p[0].is_finite() && p[1].is_finite());
        assert_eq!(p, [0.0, 0.0]);
    }

    #[test]
    fn rect_ndc_extent_matches_pixels() {
        let mut s = Scene::new(200, 100);
        s.push_rect(50, 25, 100, 50, Rgba8::WHITE);
        // 6 个顶点：tl bl tr tr bl br
        let xs: Vec<f32> = s.vertices.iter().map(|v| v.ndc[0]).collect();
        let ys: Vec<f32> = s.vertices.iter().map(|v| v.ndc[1]).collect();
        let min_x = xs.iter().cloned().fold(f32::INFINITY, f32::min);
        let max_x = xs.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
        let min_y = ys.iter().cloned().fold(f32::INFINITY, f32::min);
        let max_y = ys.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
        // 50/200 -> -0.5 ; 150/200 -> 0.5
        assert!((min_x - -0.5).abs() < 1e-6, "min_x={min_x}");
        assert!((max_x - 0.5).abs() < 1e-6, "max_x={max_x}");
        // y: 25 -> 1 - 0.5 = 0.5 ; 75 -> 1 - 1.5 = -0.5
        assert!((max_y - 0.5).abs() < 1e-6, "max_y={max_y}");
        assert!((min_y - -0.5).abs() < 1e-6, "min_y={min_y}");
    }

    #[test]
    fn clear_keeps_size_and_rotation() {
        let mut s = Scene::new(64, 32).with_rotation(90);
        s.push_rect(0, 0, 5, 5, Rgba8::WHITE);
        s.clear();
        assert!(s.vertices.is_empty());
        assert_eq!((s.width, s.height, s.rotation_deg), (64, 32, 90));
    }

    #[test]
    fn bar_grows_upward_from_bottom() {
        let mut s = Scene::new(100, 100);
        // 矩形 (0,0,10,100)，柱高 50% -> 从 y=50 到 y=100
        s.push_bar(0, 0, 10, 100, 0.5, Rgba8::WHITE);
        let ys: Vec<f32> = s.vertices.iter().map(|v| v.ndc[1]).collect();
        let max_y = ys.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
        let min_y = ys.iter().cloned().fold(f32::INFINITY, f32::min);
        // y=50 -> ndc 0.0 ; y=100 -> ndc -1.0
        assert!((max_y - 0.0).abs() < 1e-6, "max_y={max_y}");
        assert!((min_y - -1.0).abs() < 1e-6, "min_y={min_y}");
    }

    #[test]
    fn bar_level_zero_draws_nothing() {
        let mut s = Scene::new(100, 100);
        s.push_bar(0, 0, 10, 100, 0.0, Rgba8::WHITE);
        assert!(s.vertices.is_empty());
    }

    #[test]
    fn bar_level_is_clamped() {
        assert_eq!(
            BarState {
                count: 14,
                levels: [2.0; 32],
                peaks: [0.0; 32],
            }
            .level(0),
            1.0
        );
        assert_eq!(
            BarState {
                count: 14,
                levels: [-1.0; 32],
                peaks: [0.0; 32],
            }
            .level(0),
            0.0
        );
    }

    #[test]
    fn bar_count_validity_follows_spec() {
        assert!(!BarState::is_valid_count(8));
        assert!(BarState::is_valid_count(9));
        assert!(BarState::is_valid_count(32));
        assert!(!BarState::is_valid_count(33));
    }

    /// 峰值访问器口径与 `level` 一致：夹 0..1、越界取 0（P1-4 峰值帽）。
    #[test]
    fn bar_peak_is_clamped_and_indexed() {
        assert_eq!(
            BarState {
                count: 14,
                levels: [0.0; 32],
                peaks: [2.0; 32],
            }
            .peak(0),
            1.0
        );
        assert_eq!(
            BarState {
                count: 14,
                levels: [0.0; 32],
                peaks: [-1.0; 32],
            }
            .peak(0),
            0.0
        );
        // 越界取 0，不 panic。
        assert_eq!(
            BarState {
                count: 14,
                levels: [0.0; 32],
                peaks: [0.5; 32],
            }
            .peak(999),
            0.0
        );
    }

    #[test]
    fn frame_rect_draws_four_edges() {
        let mut s = Scene::new(100, 100);
        s.push_frame_rect(0, 0, 10, 10, Rgba8::WHITE);
        // 4 条边 -> 24 个顶点
        assert_eq!(vertex_count(&s), 24);
    }

    #[test]
    fn triangle_pushes_three_vertices() {
        let mut s = Scene::new(100, 100);
        s.push_triangle((10, 10), (20, 10), (15, 20), Rgba8::WHITE);
        assert_eq!(vertex_count(&s), 3);
        s.clear();
        s.push_triangle((0, 0), (1, 1), (2, 2), Rgba8::rgba(255, 0, 0, 0));
        assert!(s.vertices.is_empty(), "全透明不得产生顶点");
    }

    /// 逐顶点 alpha 必须真的乘进顶点颜色（几何羽化的核心）。
    /// 证伪：把 `push_triangle_f32_alpha` 里的乘数 `m` 全改成 1.0 ⇒ 外侧顶点
    /// 不再是 0 alpha ⇒ 红。
    #[test]
    fn triangle_f32_alpha_scales_each_vertex() {
        let mut s = Scene::new(100, 100);
        s.push_triangle_f32_alpha((10.0, 10.0), (20.0, 10.0), (30.0, 10.0), Rgba8::WHITE, [1.0, 0.5, 0.0]);
        assert_eq!(s.vertices.len(), 3);
        let a0 = s.vertices[0].color[3];
        let a1 = s.vertices[1].color[3];
        let a2 = s.vertices[2].color[3];
        assert!((a0 - 1.0).abs() < 1e-6, "首顶点应满 alpha：{a0}");
        assert!((a1 - 0.5).abs() < 1e-6, "中顶点应半 alpha：{a1}");
        assert!(a2.abs() < 1e-6, "末顶点应零 alpha（羽化外沿）：{a2}");
    }

    /// 非有限的坐标或逐顶点 alpha 必须整颗丢弃（与 `push_triangle_f32_premul` 同口径）。
    /// 证伪：删掉 `push_triangle_f32_alpha` 的 `is_finite` 守卫 ⇒ NaN/inf 被写进顶点 ⇒ 红。
    #[test]
    fn triangle_f32_alpha_rejects_non_finite_inputs() {
        let mut s = Scene::new(100, 100);
        // 非有限坐标。
        s.push_triangle_f32_alpha((f32::NAN, 10.0), (20.0, 10.0), (30.0, 10.0), Rgba8::WHITE, [1.0; 3]);
        s.push_triangle_f32_alpha(
            (10.0, 10.0),
            (f32::INFINITY, 10.0),
            (30.0, 10.0),
            Rgba8::WHITE,
            [1.0; 3],
        );
        s.push_triangle_f32_alpha(
            (10.0, 10.0),
            (20.0, 10.0),
            (30.0, f32::NEG_INFINITY),
            Rgba8::WHITE,
            [1.0; 3],
        );
        // 非有限 alpha。
        s.push_triangle_f32_alpha(
            (10.0, 10.0),
            (20.0, 10.0),
            (30.0, 10.0),
            Rgba8::WHITE,
            [1.0, f32::NAN, 0.0],
        );
        s.push_triangle_f32_alpha(
            (10.0, 10.0),
            (20.0, 10.0),
            (30.0, 10.0),
            Rgba8::WHITE,
            [f32::INFINITY, 1.0, 1.0],
        );
        assert!(s.vertices.is_empty(), "非有限坐标/alpha 不得产生顶点");
        // 有限输入仍正常产出 3 个顶点，且分量全部有限。
        s.push_triangle_f32_alpha((10.0, 10.0), (20.0, 10.0), (30.0, 10.0), Rgba8::WHITE, [1.0, 0.5, 0.0]);
        assert_eq!(s.vertices.len(), 3);
        assert!(
            s.vertices
                .iter()
                .all(|v| v.ndc.iter().all(|x| x.is_finite()) && v.color.iter().all(|x| x.is_finite()))
        );
    }

    /// 子像素三角形必须保留 f32 顶点的**小数部分**（不被量化到整数像素）。
    /// 频谱 crest 靠这个保持连续；若把 push_triangle_f32 改回内部 `.round()`，
    /// 半个像素的位移会丢失 ⇒ 红。
    #[test]
    fn triangle_f32_keeps_subpixel_position() {
        let mut s = Scene::new(100, 100);
        // x=10.5 在 w=100 上 → NDC = 10.5/100*2 - 1 = -0.79。
        // 若被 round 成 10 → -0.80，二者差 0.01，足以区分。
        s.push_triangle_f32((10.5, 10.0), (20.5, 10.0), (15.5, 20.0), Rgba8::WHITE);
        let first_x = s.vertices[0].ndc[0];
        let expected = 10.5 / 100.0 * 2.0 - 1.0;
        assert!(
            (first_x - expected).abs() < 1e-6,
            "子像素位置被量化：ndc_x={first_x} 期望 {expected}"
        );
        // 全透明仍不产生顶点。
        s.clear();
        s.push_triangle_f32((0.5, 0.5), (1.5, 1.5), (2.5, 2.5), Rgba8::rgba(255, 0, 0, 0));
        assert!(s.vertices.is_empty(), "全透明不得产生顶点");
    }

    /// 进度填充：横排从左长、竖排从上涨；`from_far_end` 时从另一侧长。
    #[test]
    fn progress_fill_directions() {
        let r = Rect::from_xywh(0, 0, 100, 4);

        let mut s = Scene::new(100, 100);
        s.push_progress(r, 0.5, false, Rgba8::WHITE);
        let xs: Vec<f32> = s.vertices.iter().map(|v| v.ndc[0]).collect();
        let min_x = xs.iter().cloned().fold(f32::INFINITY, f32::min);
        assert!((min_x - -1.0).abs() < 1e-6, "应从左端开始：{min_x}");

        s.clear();
        s.push_progress(r, 0.5, true, Rgba8::WHITE);
        let xs: Vec<f32> = s.vertices.iter().map(|v| v.ndc[0]).collect();
        let max_x = xs.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
        assert!((max_x - 1.0).abs() < 1e-6, "应从右端开始：{max_x}");

        // 竖排
        let v = Rect::from_xywh(0, 0, 4, 100);
        s.clear();
        s.push_progress(v, 0.25, true, Rgba8::WHITE);
        let ys: Vec<f32> = s.vertices.iter().map(|v| v.ndc[1]).collect();
        let min_y = ys.iter().cloned().fold(f32::INFINITY, f32::min);
        assert!((min_y - -1.0).abs() < 1e-6, "竖排从下端开始：{min_y}");
    }

    #[test]
    fn progress_fill_zero_and_full() {
        let r = Rect::from_xywh(0, 0, 100, 4);
        let mut s = Scene::new(100, 100);
        s.push_progress(r, 0.0, false, Rgba8::WHITE);
        assert!(s.vertices.is_empty(), "0% 不画");
        s.push_progress(r, 1.0, false, Rgba8::WHITE);
        assert_eq!(vertex_count(&s), 6, "100% 正好是整条矩形");
    }
}

#[cfg(test)]
mod image_tests {
    use super::*;

    #[test]
    fn push_image_emits_six_textured_vertices_with_correct_uv() {
        let mut s = Scene::new(48, 360);
        s.push_image(Rect::from_xywh(0, 0, 48, 48), Rgba8::rgba(255, 255, 255, 255));
        assert_eq!(s.vertices.len(), 6, "一个矩形 = 两个三角形 = 6 个顶点");
        // 每个顶点都必须带 mode = 1，否则着色器不采样，封面画成一片纯色。
        assert!(s.vertices.iter().all(|v| v.mode == 1.0), "所有顶点都要贴图模式");
        // UV 必须覆盖 [0,1]×[0,1]，否则封面只显示一角。
        let us: Vec<f32> = s.vertices.iter().map(|v| v.uv[0]).collect();
        let vs: Vec<f32> = s.vertices.iter().map(|v| v.uv[1]).collect();
        assert!(us.contains(&0.0) && us.contains(&1.0), "U 要覆盖 0..1：{us:?}");
        assert!(vs.contains(&0.0) && vs.contains(&1.0), "V 要覆盖 0..1：{vs:?}");
    }

    #[test]
    fn push_rect_stays_solid_and_does_not_sample_the_texture() {
        let mut s = Scene::new(48, 360);
        s.push_rect(0, 0, 10, 10, Rgba8::rgba(1, 2, 3, 255));
        assert!(s.vertices.iter().all(|v| v.mode == 0.0), "纯色矩形不能进贴图分支");
    }

    #[test]
    fn push_image_rejects_empty_rect() {
        let mut s = Scene::new(48, 360);
        s.push_image(Rect::from_xywh(0, 0, 0, 48), Rgba8::rgba(255, 255, 255, 255));
        assert!(s.is_empty(), "零宽矩形不该产生顶点");
    }

    /// 提亮版本：RGB 乘系数、alpha 不变，模式与 UV 仍与普通贴图一致。
    #[test]
    fn push_image_boost_scales_rgb_but_keeps_alpha() {
        let mut s = Scene::new(48, 48);
        s.push_image_boost_f32(0.0, 0.0, 48.0, 48.0, Rgba8::WHITE, 1.1);
        assert_eq!(s.vertices.len(), 6);
        for v in &s.vertices {
            assert_eq!(v.mode, 1.0, "仍是封面贴图模式");
            assert!((v.color[3] - 1.0).abs() < 1e-6, "alpha 不变：{:?}", v.color);
            for ch in 0..3 {
                assert!((v.color[ch] - 1.1).abs() < 1e-5, "RGB 应乘 1.1：{:?}", v.color);
            }
        }
        // 半透明 tint：预乘色 rgb 乘 boost、alpha 保持原值
        let mut s2 = Scene::new(48, 48);
        s2.push_image_boost_f32(0.0, 0.0, 48.0, 48.0, Rgba8::rgba(255, 255, 255, 128), 1.1);
        let a = 128.0 / 255.0;
        for v in &s2.vertices {
            assert!((v.color[3] - a).abs() < 1e-6);
            assert!((v.color[0] - a * 1.1).abs() < 1e-5, "{:?}", v.color);
        }
    }

    #[test]
    fn push_image_boost_clamps_boost_and_rejects_bad_geometry() {
        let mut s = Scene::new(48, 48);
        s.push_image_boost_f32(0.0, 0.0, 48.0, 48.0, Rgba8::WHITE, 9.0);
        assert!((s.vertices[0].color[0] - 2.0).abs() < 1e-6, "boost 上限 2.0");
        let mut s2 = Scene::new(48, 48);
        s2.push_image_boost_f32(0.0, 0.0, 48.0, 48.0, Rgba8::WHITE, f32::NAN);
        assert!((s2.vertices[0].color[0] - 1.0).abs() < 1e-6, "NaN 按 1.0");
        let mut s3 = Scene::new(48, 48);
        s3.push_image_boost_f32(0.0, 0.0, 0.0, 48.0, Rgba8::WHITE, 1.1);
        assert!(s3.is_empty(), "空矩形不产生顶点");
    }
}

#[cfg(test)]
mod backdrop_tests {
    use super::*;

    /// 顶点还原成像素坐标（`to_ndc` 的逆），与 `tests::px` 同口径。
    fn px(s: &Scene, v: &GpuVertex) -> (f32, f32) {
        (
            (v.ndc[0] + 1.0) / 2.0 * s.width as f32,
            (1.0 - v.ndc[1]) / 2.0 * s.height as f32,
        )
    }

    #[test]
    fn push_backdrop_emits_six_mode2_vertices_with_full_uv_and_alpha() {
        let mut s = Scene::new(200, 48);
        let r = Rect::from_xywh(4, 2, 100, 30);
        s.push_backdrop(r, 0.5);
        assert!(!s.is_empty());
        assert_eq!(s.vertices.len(), 6, "一个矩形 = 两个三角形 = 6 个顶点");
        // mode 必须是 2：既不能落进纯色分支，也不能去采样封面。
        assert!(s.vertices.iter().all(|v| v.mode == 2.0), "所有背景顶点都要 mode 2");
        // rgb 固定 1.0 占位（着色器只取 color.a），alpha 就是淡入淡出系数。
        assert!(
            s.vertices.iter().all(|v| v.color == [1.0, 1.0, 1.0, 0.5]),
            "背景顶点颜色应为 [1,1,1,opacity]"
        );
        // UV 必须覆盖整张预烘背景 [0,1]×[0,1]，且逐顶点与 push_image 的约定一致。
        let uvs: Vec<[f32; 2]> = s.vertices.iter().map(|v| v.uv).collect();
        assert_eq!(
            uvs,
            vec![[0.0, 0.0], [0.0, 1.0], [1.0, 0.0], [1.0, 0.0], [0.0, 1.0], [1.0, 1.0]],
            "UV 顺序应与 push_image 逐项一致（tl, bl, tr / tr, bl, br）"
        );
        // 顶点顺序：tl, bl, tr, tr, bl, br，位置是矩形四角（像素坐标）。
        let expect = [
            (4.0, 2.0),
            (4.0, 32.0),
            (104.0, 2.0),
            (104.0, 2.0),
            (4.0, 32.0),
            (104.0, 32.0),
        ];
        for (v, e) in s.vertices.iter().zip(expect) {
            let got = px(&s, v);
            assert!(
                (got.0 - e.0).abs() < 1e-4 && (got.1 - e.1).abs() < 1e-4,
                "顶点落在 {got:?}，应为 {e:?}"
            );
        }
        assert_eq!(s.vertices[0].ndc, s.to_ndc(4.0, 2.0));
        assert_eq!(s.vertices[5].ndc, s.to_ndc(104.0, 32.0));
    }

    /// 几何必须与 `push_image` 逐顶点、逐 UV 相同（只有 mode / alpha 语义不同）。
    /// 这样背景整帧矩形与封面图的 NDC / UV 换算不会各写一套、各错一处。
    #[test]
    fn push_backdrop_geometry_matches_push_image() {
        let r = Rect::from_xywh(5, 7, 40, 20);
        let mut img = Scene::new(48, 360);
        img.push_image(r, Rgba8::WHITE);
        let mut bg = Scene::new(48, 360);
        bg.push_backdrop(r, 1.0);
        assert_eq!(img.vertices.len(), bg.vertices.len());
        for (i, (a, b)) in img.vertices.iter().zip(&bg.vertices).enumerate() {
            assert_eq!(a.ndc, b.ndc, "第 {i} 个顶点位置不同");
            assert_eq!(a.uv, b.uv, "第 {i} 个顶点 UV 不同");
            assert_eq!(a.mode, 1.0);
            assert_eq!(b.mode, 2.0);
            assert_eq!(a.color, b.color, "不透明白封面与 opacity=1 的背景顶点色应一致");
        }
    }

    #[test]
    fn push_backdrop_zero_or_nonpositive_opacity_emits_nothing() {
        // 完全隐藏时零顶点、零成本（不应留下一层 alpha=0 的透明三角形）。
        for opacity in [0.0, -0.0, -0.25, f32::NAN] {
            let mut s = Scene::new(100, 48);
            s.push_backdrop(Rect::from_xywh(0, 0, 100, 48), opacity);
            assert!(s.is_empty(), "opacity={opacity} 不该产生顶点");
        }
    }

    #[test]
    fn push_backdrop_clamps_opacity_to_one() {
        let mut s = Scene::new(100, 48);
        s.push_backdrop(Rect::from_xywh(0, 0, 100, 48), 2.5);
        assert_eq!(s.vertices.len(), 6);
        assert!(
            s.vertices.iter().all(|v| v.color[3] == 1.0),
            "opacity 超过 1 应被 clamp 到 1"
        );
    }

    #[test]
    fn push_backdrop_rejects_empty_or_negative_rect() {
        for (w, h) in [(0, 48), (100, 0), (-1, 48), (100, -1)] {
            let mut s = Scene::new(100, 48);
            s.push_backdrop(Rect::from_xywh(0, 0, w, h), 1.0);
            assert!(s.is_empty(), "矩形 {w}×{h} 不该产生顶点");
        }
    }

    /// 与 `push_image` 一样是轴对齐的：`Scene::with_rotation` 只作用于文字层
    /// （四向任务栏的坐标由布局层换算）。若以后给背景加旋转，必须与布局层同步改。
    #[test]
    fn push_backdrop_is_axis_aligned_and_ignores_scene_rotation() {
        let r = Rect::from_xywh(0, 0, 48, 360);
        let mut rotated = Scene::new(48, 360).with_rotation(90);
        rotated.push_backdrop(r, 1.0);
        let mut plain = Scene::new(48, 360);
        plain.push_backdrop(r, 1.0);
        assert_eq!(rotated.rotation_deg, 90);
        for (a, b) in rotated.vertices.iter().zip(&plain.vertices) {
            assert_eq!(a.ndc, b.ndc, "背景顶点不应随场景文字旋转而旋转");
            assert_eq!(a.uv, b.uv);
        }
        let xs: Vec<f32> = rotated.vertices.iter().map(|v| v.ndc[0]).collect();
        let ys: Vec<f32> = rotated.vertices.iter().map(|v| v.ndc[1]).collect();
        assert!(xs.contains(&-1.0) && xs.contains(&1.0), "x 应铺满整帧：{xs:?}");
        assert!(ys.contains(&-1.0) && ys.contains(&1.0), "y 应铺满整帧：{ys:?}");
    }

    #[test]
    fn backdrop_and_cover_vertices_keep_distinct_modes() {
        let mut s = Scene::new(48, 360);
        s.push_backdrop(Rect::from_xywh(0, 0, 48, 48), 0.8);
        s.push_image(Rect::from_xywh(10, 10, 20, 20), Rgba8::WHITE);
        assert_eq!(s.vertices.iter().filter(|v| v.mode == 2.0).count(), 6);
        assert_eq!(s.vertices.iter().filter(|v| v.mode == 1.0).count(), 6);
        assert_eq!(s.vertices.iter().filter(|v| v.mode == 0.0).count(), 0);
        assert_eq!(s.vertices.len(), 12);
    }

    /// 公开 API 签名的编译期检查（无需 GPU）。
    #[test]
    fn push_backdrop_has_expected_public_signature() {
        let _: fn(&mut Scene, Rect, f32) = Scene::push_backdrop;
    }

    #[test]
    fn v21_push_image_f32_matches_integer_image_at_integer_coords() {
        let mut int_scene = Scene::new(48, 48);
        int_scene.push_image(Rect::from_xywh(5, 7, 20, 20), Rgba8::WHITE);
        let mut f_scene = Scene::new(48, 48);
        f_scene.push_image_f32(5.0, 7.0, 25.0, 27.0, Rgba8::WHITE);
        assert_eq!(int_scene.vertices, f_scene.vertices);
        assert_eq!(f_scene.vertices.len(), 6);
        // 非法输入直接忽略。
        let mut bad = Scene::new(48, 48);
        bad.push_image_f32(f32::NAN, 0.0, 10.0, 10.0, Rgba8::WHITE);
        bad.push_image_f32(10.0, 10.0, 10.0, 20.0, Rgba8::WHITE);
        assert!(bad.vertices.is_empty());
    }

    #[test]
    fn v21_push_image_f32_keeps_fractional_vertical_offset() {
        let mut whole = Scene::new(48, 48);
        whole.push_image(Rect::from_xywh(5, 7, 20, 20), Rgba8::WHITE);
        let mut frac = Scene::new(48, 48);
        frac.push_image_f32(5.0, 6.5, 25.0, 26.5, Rgba8::WHITE);
        assert_ne!(
            whole.vertices, frac.vertices,
            "0.5px 偏移必须体现在顶点上（不再 .round 归零）"
        );
        // 6.5px 对应的 NDC y 与 7px 不同。
        let y_whole = whole.vertices[0].ndc[1];
        let y_frac = frac.vertices[0].ndc[1];
        assert!((y_frac - y_whole).abs() > 1e-3);
    }

    #[test]
    fn v21_push_round_rect_f32_is_nan_safe_and_draws() {
        let mut s = Scene::new(48, 48);
        s.push_round_rect_f32(f32::NAN, 0.0, 10.0, 10.0, 4.0, Rgba8::WHITE);
        assert!(s.vertices.is_empty());
        let mut ok = Scene::new(48, 48);
        ok.push_round_rect_f32(2.0, 1.5, 22.0, 21.5, 5.0, Rgba8::rgba(0, 0, 0, 26));
        assert!(ok.vertices.len() > 6, "圆角路径应输出扇形三角形");
        assert!(ok.vertices.iter().all(|v| (v.color[3] - 26.0 / 255.0).abs() < 1e-5));
    }

    #[test]
    fn v21_scale_alpha_since_scales_only_vertices_and_texts_after_mark() {
        use crate::text::TextItem;
        let mut s = Scene::new(48, 48);
        s.push_rect(0, 0, 48, 48, Rgba8::rgba(255, 255, 255, 255));
        let base_len = s.vertices.len();
        let mark = s.mark();
        s.push_rect(1, 1, 10, 10, Rgba8::rgba(200, 100, 50, 200));
        let orig_color = s.vertices[base_len].color;
        s.push_text(
            TextItem::new(
                "月",
                16.0,
                18.0,
                Rgba8::rgba(255, 255, 255, 204),
                Rect::from_xywh(0, 0, 20, 20),
            )
            .with_karaoke(0.5, Rgba8::rgba(255, 255, 255, 255)),
        );
        s.scale_alpha_since(mark, 0.25);
        // mark 之前：完全不变。
        assert!((s.vertices[0].color[3] - 1.0).abs() < 1e-6);
        // mark 之后顶点：预乘 RGBA 四通道整体 ×0.25（相对原始顶点值）。
        let v = s.vertices[base_len];
        for ch in 0..4 {
            assert!(
                (v.color[ch] - orig_color[ch] * 0.25).abs() < 1e-5,
                "通道 {ch}: {} vs {}",
                v.color[ch],
                orig_color[ch] * 0.25
            );
        }
        // 文字：正文/亮色 alpha 都缩放。
        let t = &s.texts[0];
        assert_eq!(t.color.a, 51);
        assert_eq!(t.lit_color.a, 64);
        // NaN 系数按 0（全部透明）。
        s.scale_alpha_since(
            SceneMark {
                vertices: base_len,
                texts: 0,
            },
            f32::NAN,
        );
        assert!(s.vertices[base_len].color.iter().all(|&c| c == 0.0));
    }
}
