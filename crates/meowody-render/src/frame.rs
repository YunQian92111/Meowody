// SPDX-License-Identifier: GPL-3.0-only
//! 一帧的 CPU 侧表示：预乘 BGRA 字节。
//!
//! 这是渲染层与呈现层之间**唯一**的数据契约（R-1）。呈现层（`meowody-win`）拿到的
//! `Frame` 可以直接 `memcpy` 进 `CreateDIBSection` 的位图，再交给 `UpdateLayeredWindow`。

/// 一帧画面：自上而下、每像素 4 字节、**预乘** BGRA。
///
/// 布局与 `BITMAPINFOHEADER { biHeight = -h }` 的 DIB 完全一致（top-down），
/// 因此呈现层可以整块 `copy_nonoverlapping`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// 宽（物理像素）。
    pub width: u32,
    /// 高（物理像素）。
    pub height: u32,
    /// 每行字节数 = `width * 4`（**不含**任何 padding）。
    ///
    /// 注意：这与 wgpu 的 `copy_texture_to_buffer` 要求不同（那里 `bytes_per_row`
    /// 必须是 256 的倍数）。出队时由 [`crate::GpuContext`] 负责去掉 padding。
    pub stride: u32,
    /// 像素数据，长度恒为 `stride * height`。
    pub pixels: Vec<u8>,
}

impl Frame {
    /// 每像素字节数（32bpp BGRA）。
    pub const BYTES_PER_PIXEL: usize = 4;

    /// 分配一帧全透明的画面。
    pub fn new(width: u32, height: u32) -> Self {
        let stride = width * Self::BYTES_PER_PIXEL as u32;
        Self {
            width,
            height,
            stride,
            pixels: vec![0u8; (stride as usize) * (height as usize)],
        }
    }

    /// 尺寸是否为空（任一维为 0）。
    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// 就地调整尺寸，**复用已有分配**。
    ///
    /// # 为什么重要
    ///
    /// 20 Hz 下每帧 `vec![0u8; 155_520]` 的分配+清零实测要 ~70 µs
    /// （实测 `alloc` vs `reuse` 两档：
    /// 0.936% → 0.702%，差 0.234%，而 R-1 的判据是 <1%）。
    /// 渲染循环必须持有一个常驻 `Frame` 并逐帧复用。
    ///
    /// 尺寸不变时**不清零**——调用方下一帧会把每个像素都写一遍（`copy_from_slice`
    /// 覆盖整行），残留数据不会漏到屏幕上。
    pub fn ensure_size(&mut self, width: u32, height: u32) {
        let stride = width * Self::BYTES_PER_PIXEL as u32;
        let needed = (stride as usize) * (height as usize);
        if self.width == width && self.height == height && self.pixels.len() == needed {
            return;
        }
        self.width = width;
        self.height = height;
        self.stride = stride;
        self.pixels.resize(needed, 0u8);
    }

    /// 字节长度（`stride * height`）。
    pub fn len(&self) -> usize {
        self.pixels.len()
    }

    /// 尺寸完全相同才可复用缓冲区（呈现层据此决定是否需要重建 DIB）。
    pub fn same_size(&self, other: &Self) -> bool {
        self.width == other.width && self.height == other.height
    }

    /// 取某个像素的原始 BGRA 字节（调试与单元测试用）。
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let at = (y as usize) * (self.stride as usize) + (x as usize) * Self::BYTES_PER_PIXEL;
        Some([
            self.pixels[at],
            self.pixels[at + 1],
            self.pixels[at + 2],
            self.pixels[at + 3],
        ])
    }
}

/// 一帧的耗时分解（微秒），供 AC-NF1.2 与 R-1 出口条件取证。
///
/// 全部是**本进程单调时钟**测得的墙钟时间，不含 GPU 异步执行的重叠部分；
/// 语义见各字段文档。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameStats {
    /// 从 `render()` 入口到 `queue.submit()` 返回（CPU 提交耗时）。
    pub cpu_submit_us: u64,
    /// 从 `submit()` 返回到 `map_async` 回调被调用（含等待 GPU 完成与 PCIe/DMA 回读）。
    ///
    /// R-1 的「回读 <2 ms/帧」指的就是这一项。
    pub readback_us: u64,
    /// 把映射到的缓冲（含 padding）逐行拷进 `Frame` 的耗时。
    pub copy_us: u64,
}

impl FrameStats {
    /// 整帧端到端耗时（三项之和）。
    pub fn total_us(&self) -> u64 {
        self.cpu_submit_us
            .saturating_add(self.readback_us)
            .saturating_add(self.copy_us)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_frame_is_zeroed_and_sized() {
        let f = Frame::new(4, 3);
        assert_eq!(f.stride, 16);
        assert_eq!(f.len(), 16 * 3);
        assert!(f.pixels.iter().all(|b| *b == 0));
        assert!(!f.is_empty());
    }

    #[test]
    fn empty_frame_detected() {
        assert!(Frame::new(0, 5).is_empty());
        assert!(Frame::new(5, 0).is_empty());
    }

    #[test]
    fn pixel_accessor_bounds_checked() {
        let mut f = Frame::new(2, 2);
        f.pixels[0..4].copy_from_slice(&[1, 2, 3, 4]);
        assert_eq!(f.pixel(0, 0), Some([1, 2, 3, 4]));
        assert_eq!(f.pixel(2, 0), None);
        assert_eq!(f.pixel(0, 2), None);
    }

    #[test]
    fn pixel_offset_uses_stride() {
        let mut f = Frame::new(2, 2);
        // 第二行第一像素 = 偏移 2*4 = 8
        f.pixels[8..12].copy_from_slice(&[9, 8, 7, 6]);
        assert_eq!(f.pixel(0, 1), Some([9, 8, 7, 6]));
    }

    #[test]
    fn stats_total_is_sum() {
        let s = FrameStats {
            cpu_submit_us: 100,
            readback_us: 400,
            copy_us: 50,
        };
        assert_eq!(s.total_us(), 550);
    }

    #[test]
    fn same_size_compares_both_dims() {
        assert!(Frame::new(2, 3).same_size(&Frame::new(2, 3)));
        assert!(!Frame::new(2, 3).same_size(&Frame::new(3, 2)));
    }

    #[test]
    fn ensure_size_reuses_allocation_when_unchanged() {
        let mut f = Frame::new(4, 4);
        let cap_before = f.pixels.capacity();
        let ptr_before = f.pixels.as_ptr();
        f.ensure_size(4, 4);
        assert_eq!(f.pixels.capacity(), cap_before);
        assert_eq!(f.pixels.as_ptr(), ptr_before, "尺寸不变时不得重新分配");
        assert_eq!((f.width, f.height, f.stride), (4, 4, 16));
    }

    #[test]
    fn ensure_size_grows_and_fixes_metadata() {
        let mut f = Frame::new(2, 2);
        f.ensure_size(5, 3);
        assert_eq!((f.width, f.height, f.stride), (5, 3, 20));
        assert_eq!(f.pixels.len(), 20 * 3);
    }

    #[test]
    fn ensure_size_shrinks_len() {
        let mut f = Frame::new(10, 10);
        f.ensure_size(2, 2);
        assert_eq!(f.pixels.len(), 16);
        assert_eq!((f.width, f.height), (2, 2));
    }
}
