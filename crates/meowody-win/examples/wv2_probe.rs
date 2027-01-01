// SPDX-License-Identifier: GPL-3.0-only
//! 批次 1 排障用最小探针（不是产品代码，不影响 `web_settings` 模块）。
//!
//! 目的：用「普通可见窗口 + 直接调用 WebView2」判断
//! 「`NavigateToString` 后永远没有 `NavigationCompleted`、页面停在 about:blank」是
//! `web_settings` 模块用法问题，还是运行环境/宿主环境问题。
//!
//! 用法：
//!   wv2_probe.exe [tostring|data] [seconds] [data_dir_name]
//! 环境变量：
//!   MEOWODY_PROBE_DEBUG_PORT=9223   追加 `--remote-debugging-port=9223`
//!   MEOWODY_PROBE_SHOW_LATE=1       先隐藏创建窗口 → 建环境/控制器 → 再 ShowWindow → 再导航
//!                                   （复刻 web_settings fix3–5 的顺序，用于对照）
//!   MEOWODY_PROBE_NO_OCCLUSION=1    不追加 `--disable-features=CalculateNativeWinOcclusion`
//!
//! 输出：`[probe] ...` 行打到 stderr（重定向到日志文件）。`NAV_COMPLETED` 行是判定依据。

use std::ffi::c_void;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use webview2_com::Microsoft::Web::WebView2::Win32 as wv2;
use webview2_com::{
    CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, NavigationCompletedEventHandler,
};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, HBRUSH, UpdateWindow};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetForegroundWindow, IDC_ARROW,
    IsWindowVisible, LoadCursorW, MSG, PM_REMOVE, PeekMessageW, PostQuitMessage, RegisterClassW, SW_SHOWNORMAL,
    SetForegroundWindow, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WM_DESTROY, WNDCLASSW, WS_OVERLAPPEDWINDOW,
    WS_VISIBLE,
};
use windows::core::PCWSTR;
use windows061::core::PCWSTR as PCWSTR61;

const CLASS: &str = "MeowodyWV2Probe";
const TITLE: &str = "Meowody WV2 Probe";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn probe_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// 泵消息直到 `rx` 收到值或超时（返回 `None`）。
fn pump_wait<T>(rx: &Receiver<T>, timeout: Duration) -> Option<T> {
    let deadline = Instant::now() + timeout;
    let mut msg = MSG::default();
    loop {
        match rx.try_recv() {
            Ok(v) => return Some(v),
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => return None,
        }
        if Instant::now() >= deadline {
            return None;
        }
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            match rx.try_recv() {
                Ok(v) => return Some(v),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => return None,
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// 只泵消息、不等待（给页面一点时间完成绘制/CDP 可观察）。
fn pump_for(duration: Duration) {
    let deadline = Instant::now() + duration;
    let mut msg = MSG::default();
    while Instant::now() < deadline {
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).cloned().unwrap_or_else(|| "tostring".into());
    let secs: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(20);
    let data_name = args.get(3).cloned().unwrap_or_else(|| "wv2probe-data".into());
    let show_late = std::env::var("MEOWODY_PROBE_SHOW_LATE").ok().as_deref() == Some("1");
    let t0 = Instant::now();
    eprintln!(
        "[probe] start mode={mode} secs={secs} data={data_name} show_late={show_late} pid={}",
        std::process::id()
    );

    // 与 demo 对齐的候选差异之一：进程 DPI 感知（Per-Monitor V2）。
    if std::env::var("MEOWODY_PROBE_DPI").ok().as_deref() == Some("1") {
        match meowody_win::enable_per_monitor_v2() {
            Ok(level) => eprintln!("[probe] dpi_awareness={}", level.name()),
            Err(error) => eprintln!("[probe] dpi_awareness_failed: {error}"),
        }
    }

    // ---- 1) COM STA ----
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    eprintln!("[probe] coinit hr=0x{:08X}", hr.0 as u32);

    // ---- 2) 普通 Win32 窗口（默认：创建即 WS_VISIBLE）----
    let hinstance: HINSTANCE = unsafe { GetModuleHandleW(None) }.expect("GetModuleHandleW").into();
    let class_w = wide(CLASS);
    let title_w = wide(TITLE);
    let wc = WNDCLASSW {
        style: Default::default(),
        lpfnWndProc: Some(probe_wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: Default::default(),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
        hbrBackground: HBRUSH(((COLOR_WINDOW.0 as usize) + 1) as *mut c_void),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: PCWSTR(class_w.as_ptr()),
    };
    let atom = unsafe { RegisterClassW(&wc) };
    eprintln!("[probe] class_atom={atom}");
    let style = if show_late {
        WS_OVERLAPPEDWINDOW
    } else {
        WS_OVERLAPPEDWINDOW | WS_VISIBLE
    };
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            style,
            80,
            80,
            960,
            680,
            None,
            None,
            Some(hinstance),
            None,
        )
    }
    .expect("CreateWindowExW");
    if !show_late {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = UpdateWindow(hwnd);
        }
    }
    eprintln!(
        "[probe] window hwnd=0x{:X} visible={} at_ms={}",
        hwnd.0 as usize,
        unsafe { IsWindowVisible(hwnd).as_bool() },
        t0.elapsed().as_millis()
    );

    // ---- 3) 环境（默认独立用户数据目录 + occlusion flag + 可选调试端口）----
    let mut browser_args = String::new();
    if std::env::var("MEOWODY_PROBE_NO_OCCLUSION").ok().as_deref() != Some("1") {
        browser_args.push_str("--disable-features=CalculateNativeWinOcclusion");
    }
    if let Ok(port) = std::env::var("MEOWODY_PROBE_DEBUG_PORT") {
        let port = port.trim().to_string();
        if !port.is_empty() {
            if !browser_args.is_empty() {
                browser_args.push(' ');
            }
            browser_args.push_str(&format!("--remote-debugging-port={port}"));
        }
    }
    eprintln!("[probe] browser_args={browser_args:?}");
    let options = CoreWebView2EnvironmentOptions::default();
    if !browser_args.is_empty() {
        unsafe { options.set_additional_browser_arguments(browser_args.clone()) };
    }
    let options: wv2::ICoreWebView2EnvironmentOptions = options.into();

    let data_dir = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA"))
        .join("Meowody")
        .join(&data_name);
    std::fs::create_dir_all(&data_dir).expect("create data dir");
    let data_w = wide(&data_dir.to_string_lossy());
    eprintln!("[probe] user_data={}", data_dir.display());

    let (tx_env, rx_env) = mpsc::channel::<(bool, String, Option<wv2::ICoreWebView2Environment>)>();
    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |error_code, environment| {
        let _ = tx_env.send((error_code.is_ok(), format!("{error_code:?}"), environment));
        Ok(())
    }));
    unsafe {
        wv2::CreateCoreWebView2EnvironmentWithOptions(PCWSTR61::null(), PCWSTR61(data_w.as_ptr()), &options, &handler)
    }
    .expect("CreateCoreWebView2EnvironmentWithOptions call");
    let (env_ok, env_dbg, env) = match pump_wait(&rx_env, Duration::from_secs(25)) {
        Some(v) => v,
        None => {
            eprintln!("[probe] ENV_TIMEOUT");
            return;
        }
    };
    eprintln!(
        "[probe] env_callback ok={env_ok} at_ms={} dbg={env_dbg}",
        t0.elapsed().as_millis()
    );
    let Some(env) = env else {
        eprintln!("[probe] ENV_NONE");
        return;
    };

    // ---- 4) 控制器 ----
    let (tx_ctrl, rx_ctrl) = mpsc::channel::<(bool, String, Option<wv2::ICoreWebView2Controller>)>();
    let controller_handler =
        CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |error_code, controller| {
            let _ = tx_ctrl.send((error_code.is_ok(), format!("{error_code:?}"), controller));
            Ok(())
        }));
    let parent = windows061::Win32::Foundation::HWND(hwnd.0);
    unsafe { env.CreateCoreWebView2Controller(parent, &controller_handler) }
        .expect("CreateCoreWebView2Controller call");
    let (ctrl_ok, ctrl_dbg, controller) = match pump_wait(&rx_ctrl, Duration::from_secs(25)) {
        Some(v) => v,
        None => {
            eprintln!("[probe] CONTROLLER_TIMEOUT");
            return;
        }
    };
    eprintln!(
        "[probe] controller_callback ok={ctrl_ok} at_ms={} dbg={ctrl_dbg}",
        t0.elapsed().as_millis()
    );
    let Some(controller) = controller else {
        eprintln!("[probe] CONTROLLER_NONE");
        return;
    };
    unsafe {
        let _ = controller.SetIsVisible(true);
    }
    let mut client = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut client);
    }
    let bounds = windows061::Win32::Foundation::RECT {
        left: 0,
        top: 0,
        right: client.right,
        bottom: client.bottom,
    };
    unsafe {
        let _ = controller.SetBounds(bounds);
    }
    let webview: wv2::ICoreWebView2 = unsafe { controller.CoreWebView2() }.expect("CoreWebView2");
    eprintln!(
        "[probe] controller_ready at_ms={} bounds={}x{}",
        t0.elapsed().as_millis(),
        client.right,
        client.bottom
    );

    if show_late {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = UpdateWindow(hwnd);
        }
        eprintln!(
            "[probe] show_late shown visible={} at_ms={}",
            unsafe { IsWindowVisible(hwnd).as_bool() },
            t0.elapsed().as_millis()
        );
    }

    // ---- 5) 导航完成回调 ----
    let (tx_nav, rx_nav) = mpsc::channel::<(bool, i32)>();
    let nav_handler = NavigationCompletedEventHandler::create(Box::new(move |_sender, args| {
        let mut success = windows061::core::BOOL(0);
        let mut status = wv2::COREWEBVIEW2_WEB_ERROR_STATUS::default();
        let has_args = args.is_some();
        if let Some(a) = args.as_ref() {
            unsafe {
                let _ = a.IsSuccess(&mut success);
                let _ = a.WebErrorStatus(&mut status);
            }
        }
        eprintln!(
            "[probe] NAV_COMPLETED at_ms={} has_args={has_args} success={} status={}",
            t0.elapsed().as_millis(),
            success.as_bool(),
            status.0
        );
        let _ = tx_nav.send((success.as_bool(), status.0));
        Ok(())
    }));
    let mut nav_token: i64 = 0;
    unsafe { webview.add_NavigationCompleted(&nav_handler, &mut nav_token) }.expect("add_NavigationCompleted");

    // 候选差异：web_settings 的 show_window() 在 ShowWindow 后还调用了 SetForegroundWindow + UpdateWindow。
    if std::env::var("MEOWODY_PROBE_FG").ok().as_deref() == Some("1") {
        unsafe {
            let _ = SetForegroundWindow(hwnd);
            let _ = UpdateWindow(hwnd);
        }
        eprintln!(
            "[probe] SetForegroundWindow called; fg_self={} at_ms={}",
            unsafe { GetForegroundWindow() == hwnd },
            t0.elapsed().as_millis()
        );
    }

    // ---- 6) 导航 ----
    if mode == "data" {
        let url_w = wide("data:text/html,<h1>probe data url</h1><p>ok</p>");
        unsafe { webview.Navigate(PCWSTR61(url_w.as_ptr())) }.expect("Navigate(data:)");
        eprintln!("[probe] Navigate(data:) called at_ms={}", t0.elapsed().as_millis());
    } else {
        let html = "<!doctype html><html><head><title>probe</title></head><body style=\"background:#123\"><h1 style=\"color:#fff\">hello probe</h1><p>NavigateToString works</p></body></html>";
        let html_w = wide(html);
        unsafe { webview.NavigateToString(PCWSTR61(html_w.as_ptr())) }.expect("NavigateToString");
        eprintln!(
            "[probe] NavigateToString called at_ms={} visible={}",
            t0.elapsed().as_millis(),
            unsafe { IsWindowVisible(hwnd).as_bool() }
        );
    }

    let mut got = false;
    if let Some((ok, st)) = pump_wait(&rx_nav, Duration::from_secs(secs)) {
        eprintln!(
            "[probe] nav result success={ok} status={st} at_ms={}",
            t0.elapsed().as_millis()
        );
        got = true;
    } else {
        eprintln!("[probe] NAV_TIMEOUT after {secs}s");
    }

    // 诊断：tostring 失败时再试一次 data: URL（同一 WebView）。
    if !got && mode == "tostring" {
        let url_w = wide("data:text/html,<h1>probe data url</h1>");
        unsafe { webview.Navigate(PCWSTR61(url_w.as_ptr())) }.expect("Navigate(data:) fallback");
        eprintln!(
            "[probe] fallback Navigate(data:) called at_ms={}",
            t0.elapsed().as_millis()
        );
        if let Some((ok, st)) = pump_wait(&rx_nav, Duration::from_secs(10)) {
            eprintln!(
                "[probe] fallback nav result success={ok} status={st} at_ms={}",
                t0.elapsed().as_millis()
            );
            got = true;
        } else {
            eprintln!("[probe] FALLBACK_NAV_TIMEOUT");
        }
    }

    // 留 1.5s 让页面绘制 / CDP 可观察。
    pump_for(Duration::from_millis(1500));
    eprintln!(
        "[probe] final got_nav={got} visible={} total_ms={}",
        unsafe { IsWindowVisible(hwnd).as_bool() },
        t0.elapsed().as_millis()
    );
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    pump_for(Duration::from_millis(400));
    eprintln!("[probe] done");
}
