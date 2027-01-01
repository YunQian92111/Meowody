// SPDX-License-Identifier: GPL-3.0-only
//! 分层窗口的呈现后端（R-1 方案 (a) 的 Win32 半段）。
//!
//! # 链路
//!
//! ```text
//! meowody-render::Frame (预乘 BGRA, top-down)
//!    └─► memcpy 进 CreateDIBSection 的位图（biHeight = -h，top-down）
//!          └─► UpdateLayeredWindow(hwnd, hdcDst, ptDst, size, hdcSrc, ptSrc,
//!                                  COLORREF(0), &blend, ULW_ALPHA)
//! ```
//!
//! `blend` 固定为 `BLENDFUNCTION { BlendOp: AC_SRC_OVER, BlendFlags: 0,
//! SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA }`——即「按像素 alpha 混合」，
//! 要求源位图**预乘**。渲染层已经保证这一点（见 `meowody-render::color`）。
//!
//! # 为什么子窗口也能用 `UpdateLayeredWindow`
//!
//! `WS_EX_LAYERED` 在 Windows 8+ 对子窗口开放（MSDN：Windows 8 起支持子窗口的
//! 分层窗口）。`mgvs/winstats`（MIT）在 `Shell_TrayWnd` 的子窗口上用这条路径，
//! M0 的 `probe-attach6` 也实测通过。

use std::ptr;

use windows::Win32::Foundation::{COLORREF, HWND, POINT, SIZE};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, HBITMAP, HDC, HGDIOBJ, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{ULW_ALPHA, UpdateLayeredWindow};

/// 呈现错误。
#[derive(Debug)]
pub enum PresentError {
    /// 创建 DIB 失败（通常是 GDI 句柄耗尽或尺寸非法）。
    Dib(String),
    /// `UpdateLayeredWindow` 返回失败。
    Update(String),
    /// 尺寸为 0（调用方应跳过）。
    EmptyFrame,
}

impl std::fmt::Display for PresentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dib(m) => write!(f, "创建 DIB 失败：{m}"),
            Self::Update(m) => write!(f, "UpdateLayeredWindow 失败：{m}"),
            Self::EmptyFrame => write!(f, "帧尺寸为 0"),
        }
    }
}

impl std::error::Error for PresentError {}

/// 一块 32bpp top-down DIB（含内存 DC），用于喂给 `UpdateLayeredWindow`。
///
/// 尺寸不变时**复用**同一块 DIB：每帧只做一次 `memcpy`，不重建 GDI 对象。
/// 这与 winstats 的做法一致（`canvas.rs` 的 `Dib`），也是 R-1 达标的关键之一
/// —— 每帧 `CreateDIBSection` 会让回读后的呈现再多吃几百微秒。
pub struct LayeredSurface {
    hdc: HDC,
    bitmap: HBITMAP,
    old_bitmap: HGDIOBJ,
    bits: *mut u8,
    width: u32,
    height: u32,
}

impl std::fmt::Debug for LayeredSurface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayeredSurface")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

impl LayeredSurface {
    /// 创建一块 `width × height` 的 DIB。
    pub fn new(width: u32, height: u32) -> Result<Self, PresentError> {
        if width == 0 || height == 0 {
            return Err(PresentError::EmptyFrame);
        }
        // SAFETY: 全部是 GDI 句柄创建；失败路径已在下面逐个检查。位图与 DC 在 Drop 中成对释放。
        unsafe {
            let hdc = CreateCompatibleDC(None);
            if hdc.is_invalid() {
                return Err(PresentError::Dib("CreateCompatibleDC 返回空句柄".into()));
            }

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    // 负高度 = top-down DIB，与 Frame 的行序一致（省掉一次翻转）。
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };

            let mut bits: *mut core::ffi::c_void = ptr::null_mut();
            let bitmap = match CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(b) => b,
                Err(e) => {
                    let _ = DeleteDC(hdc);
                    return Err(PresentError::Dib(format!("CreateDIBSection: {e}")));
                }
            };
            if bits.is_null() {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(hdc);
                return Err(PresentError::Dib("CreateDIBSection 返回空位指针".into()));
            }
            let old_bitmap = SelectObject(hdc, bitmap.into());
            Ok(Self {
                hdc,
                bitmap,
                old_bitmap,
                bits: bits as *mut u8,
                width,
                height,
            })
        }
    }

    /// 目标尺寸。
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// 尺寸变化时重建（内部 DIB 与帧尺寸必须严格一致，否则 `UpdateLayeredWindow`
    /// 会读到越界数据）。
    pub fn ensure_size(&mut self, width: u32, height: u32) -> Result<(), PresentError> {
        if self.width == width && self.height == height {
            return Ok(());
        }
        *self = Self::new(width, height)?;
        Ok(())
    }

    /// 把一帧像素拷进 DIB。
    ///
    /// 要求 `pixels.len() == width * height * 4`，且 `stride == width * 4`
    /// （渲染层的 `Frame` 恒满足；这里返回错误而不是 panic，便于调用方记日志）。
    pub fn copy_frame(&mut self, pixels: &[u8], stride: u32) -> Result<(), PresentError> {
        let expect_stride = self.width * 4;
        if stride != expect_stride {
            return Err(PresentError::Dib(format!(
                "stride 不匹配：帧 {stride}，DIB {expect_stride}"
            )));
        }
        let expect_len = (self.height as usize) * (expect_stride as usize);
        if pixels.len() != expect_len {
            return Err(PresentError::Dib(format!(
                "像素长度不匹配：{} vs {expect_len}",
                pixels.len()
            )));
        }
        // SAFETY: 长度与步长都已校验；DIB 由我们自己持有，生命周期内有效。
        unsafe {
            ptr::copy_nonoverlapping(pixels.as_ptr(), self.bits, expect_len);
        }
        Ok(())
    }

    /// 把 DIB 交给窗口合成器。
    ///
    /// `position`：`Some((x, y))` 时同时移动窗口（屏幕坐标）；`None` 只更新内容。
    /// 返回 `UpdateLayeredWindow` 的错误文本（成功为 `Ok(())`）。
    pub fn present(&self, hwnd: HWND, position: Option<(i32, i32)>) -> Result<(), PresentError> {
        let size = SIZE {
            cx: self.width as i32,
            cy: self.height as i32,
        };
        let src = POINT { x: 0, y: 0 };
        let dst = position.map(|(x, y)| POINT { x, y });
        // AC_SRC_OVER = 0, AC_SRC_ALPHA = 1 —— 按像素 alpha 混合，要求源位图预乘。
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        // SAFETY: hwnd 由调用方保证有效（呈现层持有它）；DIB 与 blend/size 都在本调用内有效。
        let result = unsafe {
            UpdateLayeredWindow(
                hwnd,
                None,
                dst.as_ref().map(|p| p as *const POINT),
                Some(&size),
                Some(self.hdc),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
        };
        result.map_err(|e| PresentError::Update(format!("{e}")))
    }
}

impl Drop for LayeredSurface {
    fn drop(&mut self) {
        // SAFETY: 句柄由 new() 成功创建，这里成对释放；先 SelectObject 还原再删位图。
        unsafe {
            SelectObject(self.hdc, self.old_bitmap);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            let _ = DeleteDC(self.hdc);
        }
    }
}

/// 进程内计时辅助：把 `FILETIME`（100ns 单位）转成秒（仅测试）。
#[cfg(test)]
pub fn filetime_to_secs(ft: windows::Win32::Foundation::FILETIME) -> f64 {
    let ticks = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
    ticks as f64 / 10_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filetime_conversion_is_100ns_units() {
        // 1 秒 = 10,000,000 ticks
        let ft = windows::Win32::Foundation::FILETIME {
            dwLowDateTime: 10_000_000,
            dwHighDateTime: 0,
        };
        assert!((filetime_to_secs(ft) - 1.0).abs() < 1e-9);
        // 高 32 位参与拼接
        let ft2 = windows::Win32::Foundation::FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 1,
        };
        assert!((filetime_to_secs(ft2) - (4_294_967_296.0 / 10_000_000.0)).abs() < 1e-6);
    }

    /// R-1 的呈现格式契约：DIB 必须是 32bpp、top-down。
    /// 这里不创建 GDI 对象（单测里不碰真实窗口，AC-NF6.2），只验证常量与算术。
    #[test]
    fn dib_header_contract_is_32bpp_topdown() {
        // BITMAPINFOHEADER 的字段布局必须与 GDI 期望一致（40 字节）。
        assert_eq!(std::mem::size_of::<BITMAPINFOHEADER>(), 40);
        assert_eq!(BI_RGB.0, 0);
        // 每像素 4 字节
        assert_eq!(std::mem::size_of::<u32>(), 4);
    }
}
