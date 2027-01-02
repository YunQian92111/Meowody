// SPDX-License-Identifier: GPL-3.0-only
//! meowody-render —— wgpu 渲染层。
//!
//! # 职责（§8.2）
//!
//! 拥有全部 GPU 资源（`Device` / `Queue` / 纹理 / 管线），按「布局 + 状态」快照画一帧，
//! 然后把帧交给**呈现层**。本 crate **不认识窗口，也不调用任何 Win32**：
//! - 渲染目标是**离屏纹理**（`Bgra8Unorm`，预乘 alpha），不是 swapchain；
//! - 呈现方式（R-1 的 (a)/(b)/(c)）由 `meowody-win` 决定，本层只提供 `Frame`（BGRA 字节 + 尺寸）。
//!
//! 这样 R-1 的三条候选方案对本 crate 全部透明：换呈现方案不需要改渲染代码，
//! 也不会把 `windows` 依赖带进渲染层（AC-NF7.6 的依赖边界）。
//!
//! # 为什么是 Bgra8Unorm 而不是 Bgra8UnormSrgb
//!
//! 目标格式是 `UpdateLayeredWindow` 要的 32bpp BGRA。**必须用非 sRGB 格式**：
//! - `Bgra8Unorm` 存的是「已经编码好的 sRGB 值」，与 GDI/DWM 对 DIB 的解释一致；
//! - `Bgra8UnormSrgb` 会在写入时做 linear→sRGB 编码，回读出来的字节会被二次编码，
//!   颜色整体偏亮。
//!
//! 代价是 GPU 侧的混合发生在 sRGB 数值空间而非线性空间。对「不透明背景 + 抗锯齿文字」
//! 这种用例差异不可见，而 `UpdateLayeredWindow` 的正确性是硬要求，故取 `Bgra8Unorm`。

mod color;
mod fonts;
mod frame;
mod gpu;
pub mod lyric_view;
mod scene;
mod text;
mod theme;
pub mod vertical;

pub use color::Rgba8;
pub use fonts::FontPreload;
pub use frame::{Frame, FrameStats};
pub use gpu::{GpuContext, GpuError, ReadbackStats};
pub use lyric_view::{LrcLineTiming, LyricColorInput, LyricColors, LyricEffectConfig, LyricWordInput, LyricWordSpan};
pub use scene::{BarEnd, BarState, GpuVertex, Scene};
pub use text::{FONT_FAMILY, Overflow, TextAlign, TextItem, TextLayer};
pub use theme::Theme;
pub use vertical::{
    CompactRowMetrics, PUNCT_DY_RATIO, Segment, VERT_FORMS, is_upright, resolve_vertical_colors, split_segments,
    vert_form, vertical_colors_with_fade,
};

/// 渲染层自检值：必须是 `meowody-core` 的唯一定义（`SHORT_EDGE_EPX`）。
pub fn render_layer_ready() -> i32 {
    meowody_core::SHORT_EDGE_EPX
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_layer_uses_core_constants() {
        assert_eq!(render_layer_ready(), meowody_core::SHORT_EDGE_EPX);
    }

    /// R-1 的像素格式必须与 `UpdateLayeredWindow` 的 DIB 一致（32bpp BGRA、预乘）。
    #[test]
    fn frame_format_is_32bpp_bgra() {
        assert_eq!(Frame::BYTES_PER_PIXEL, 4);
        let f = Frame::new(3, 2);
        assert_eq!(f.pixels.len(), 3 * 2 * 4);
        assert_eq!(f.width, 3);
        assert_eq!(f.height, 2);
    }
}
