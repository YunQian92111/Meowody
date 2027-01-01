// SPDX-License-Identifier: GPL-3.0-only
//! P5 Phase 0 帧率探针：实测当前呈现路径（`UpdateLayeredWindow` + `DwmFlush`）的
//! 显示同步节拍与单帧拷贝 / 合成开销，用真实数据决定是否需要迁到 GPU swapchain / DirectComposition。
//!
//! 运行：`cargo run --release --example frame_clock_probe`
//! 输出：`display_hz=<hz> source=<...>`、`present_avg_ms=...`、`present_p95_ms=...`、
//!       `achieved_fps=...`、`idle_avg_ms=...`（纯 FrameClock 对照）。
//!
//! 探针只创建一个 480×48 的 WS_EX_LAYERED 测试窗（不与产品窗口冲突），跑固定 180 帧后自动退出。

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;
use std::time::Instant;

use meowody_win::wait::{FrameClock, FrameTimer, RefreshSource};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, HGDIOBJ, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, ULW_ALPHA, UpdateLayeredWindow, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_POPUP,
};

const W: i32 = 480;
const H: i32 = 48;
const FRAMES: usize = 180;

unsafe extern "system" fn probe_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn percentile(samples: &[f64], p: f64) -> f64 {
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn main() -> Result<(), String> {
    unsafe {
        let class_name = windows::core::w!("Meowody.FrameProbe");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(probe_wndproc),
            hInstance: HINSTANCE::default(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let atom = RegisterClassW(&wc);
        if atom == 0 {
            return Err("RegisterClassW 失败".into());
        }
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW,
            class_name,
            windows::core::w!("Meowody Frame Probe"),
            WS_POPUP,
            40,
            40,
            W,
            H,
            None, // hMenu
            None, // hInstance
            Some(HINSTANCE::default()),
            None, // lpParam
        )
        .map_err(|e| format!("CreateWindowExW: {e}"))?;

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: W,
                biHeight: -H,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            bmiColors: [Default::default()],
        };
        let mut bits: *mut c_void = null_mut();
        let bmp = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            .map_err(|e| format!("CreateDIBSection: {e}"))?;
        if bits.is_null() {
            return Err("DIB bits 为空".into());
        }
        let px = std::slice::from_raw_parts_mut(bits as *mut u32, (W * H) as usize);
        for (i, p) in px.iter_mut().enumerate() {
            *p = 0x40_2030E0 | (((i % W as usize) as u32) << 24);
        }
        let dc = CreateCompatibleDC(None);
        let old = SelectObject(dc, HGDIOBJ(bmp.0));
        let size = SIZE { cx: W, cy: H };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };

        let clock = FrameClock::new(hwnd);
        // 高刷屏必须先解锁 1ms 定时器粒度，否则默认 15.6ms 会把 165Hz 拖到 ~65Hz。
        meowody_win::wait::begin_high_resolution_timers();
        let mut timer = FrameTimer::new()?;
        let mut deadline = Instant::now();
        // 预热 10 帧让 DWM 进入稳定态。
        for _ in 0..10 {
            clock.wait_frame(&mut timer, &mut deadline);
            let _ = UpdateLayeredWindow(
                hwnd,
                None,
                None,
                Some(&size),
                Some(dc),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            let _ = DwmFlush();
        }

        // ① 对照：仅按显示节拍等待（不呈现）。
        let mut idle = Vec::with_capacity(FRAMES);
        deadline = Instant::now();
        for _ in 0..FRAMES {
            let t0 = Instant::now();
            clock.wait_frame(&mut timer, &mut deadline);
            idle.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        let idle_start = Instant::now();
        deadline = Instant::now();
        for _ in 0..FRAMES {
            clock.wait_frame(&mut timer, &mut deadline);
        }
        let idle_fps = FRAMES as f64 / idle_start.elapsed().as_secs_f64();

        // ② 现行呈现路径：UpdateLayeredWindow + DwmFlush（480×48 媒体条尺寸）。
        let mut present = Vec::with_capacity(FRAMES);
        let mut copy = Vec::with_capacity(FRAMES);
        deadline = Instant::now();
        let present_start = Instant::now();
        for _ in 0..FRAMES {
            let t0 = Instant::now();
            clock.wait_frame(&mut timer, &mut deadline);
            let copy_t0 = Instant::now();
            let ok = UpdateLayeredWindow(
                hwnd,
                None,
                None,
                Some(&size),
                Some(dc),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            let _ = DwmFlush();
            copy.push(copy_t0.elapsed().as_secs_f64() * 1000.0);
            present.push(t0.elapsed().as_secs_f64() * 1000.0);
            if ok.is_err() {
                return Err("UpdateLayeredWindow 失败".into());
            }
        }
        let present_fps = FRAMES as f64 / present_start.elapsed().as_secs_f64();

        let avg = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
        println!("display_hz={} source={:?}", clock.refresh_hz(), clock.source());
        println!(
            "idle_frame_avg_ms={:.3} idle_p95_ms={:.3} idle_fps={:.1}",
            avg(&idle),
            percentile(&idle, 0.95),
            idle_fps
        );
        println!(
            "present_frame_avg_ms={:.3} present_p95_ms={:.3} present_fps={:.1}",
            avg(&present),
            percentile(&present, 0.95),
            present_fps
        );
        println!(
            "present_call_avg_ms={:.3} present_call_p95_ms={:.3} budget_165hz_ms={:.3} budget_240hz_ms={:.3}",
            avg(&copy),
            percentile(&copy, 0.95),
            1000.0 / 165.0,
            1000.0 / 240.0
        );
        println!(
            "verdict={}",
            if clock.source() == RefreshSource::Fallback {
                "fallback_no_display_query"
            } else if percentile(&copy, 0.95) < 1000.0 / 165.0 {
                "layered_window_within_165hz_budget"
            } else {
                "consider_gpu_swapchain_or_direct_composition"
            }
        );

        meowody_win::wait::end_high_resolution_timers();
        SelectObject(dc, old);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(dc);
        let _ = DestroyWindow(hwnd);
    }
    Ok(())
}
