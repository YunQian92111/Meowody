// SPDX-License-Identifier: GPL-3.0-only
//! 批次 11：托盘玻璃菜单独立验收 demo（不触碰真实托盘图标与用户配置）。
//!
//! 运行：
//! ```text
//! cargo build --release --offline -p meowody-win --example tray_menu_demo
//! ```
//!
//! 交互：
//! - 在 demo 窗口内**左键或右键单击** → 打开托盘玻璃菜单（锚定到模拟托盘图标矩形，或光标兜底）；
//! - 菜单内：↑ / ↓ / Tab / Shift+Tab 移动焦点，Enter / Space 激活，Esc 关闭；← / → 无效；
//! - demo 窗口聚焦时按 `T` 切换深 / 浅主题、`V` 模拟外部切换媒体条可见性、Esc 退出 demo。
//!
//! 动作语义（仅记录日志与计数，不开真实窗口）：
//! - `ToggleVisible`：翻转 demo `visible` 并写日志（重新打开菜单可验证勾选框与头部状态同步）；
//! - 其余非退出项：各计一次并打日志；
//! - `Quit`：结束 demo 进程（exit code 0）。
//!
//! 诊断环境变量：
//! * `MEOWODY_TRAY_THEME=dark|light`（默认 dark）
//! * `MEOWODY_TRAY_VISIBLE=1|0`（默认 1）
//! * `MEOWODY_GLASS_REDUCED=1` —— 模拟减少动效
//! * `MEOWODY_GLASS_FORCE_SOLID=1`（或 `MEOWODY_TRAY_FORCE_SOLID=1`）—— 强制实底降级
//! * `MEOWODY_TRAY_ICON_RECT=x,y,w,h` —— 指定模拟托盘图标屏幕物理矩形（默认在 demo 所在显示器工作区右下角）
//! * `MEOWODY_TRAY_EDGE=bottom|top|left|right` —— 显式指定任务栏贴边（默认 None 按图标位置推断）
//! * `MEOWODY_TRAY_CURSOR_ANCHOR=1` —— 传 `icon_rect=None` 测光标锚点兜底
//! * `MEOWODY_TRAY_ICON=fallback` —— 不用 exe 图标，强制画内置三柱兜底图标
//! * `MEOWODY_TRAY_DEMO_POS=x,y` / `MEOWODY_TRAY_DEMO_SIZE=w,h` —— demo 窗口屏幕位置与尺寸（物理像素）
//! * `MEOWODY_TRAY_AUTOOPEN=1` —— 窗口显示 600 ms 后自动弹一次菜单（供截图脚本使用）

use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use meowody_win::appicon::extract_icon_from_exe;
use meowody_win::glass_menu::MenuArtwork;
use meowody_win::taskbar::Edge;
use meowody_win::tray_menu::{self, TrayMenuAction, TrayMenuHost, TrayMenuModel};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, BeginPaint, CLIP_DEFAULT_PRECIS, CreateFontIndirectW, DEFAULT_CHARSET, DEFAULT_PITCH, DT_LEFT,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, EndPaint, FF_DONTCARE, FillRect, HGDIOBJ,
    InvalidateRect, LOGFONTW, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    UpdateWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
    GetCursorPos, GetForegroundWindow, GetMessageW, GetWindowRect, IDC_ARROW, KillTimer, LoadCursorW, MSG,
    PostQuitMessage, RegisterClassExW, SW_SHOWNORMAL, SetTimer, ShowWindow, TranslateMessage, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONUP, WM_PAINT, WM_RBUTTONUP, WM_TIMER,
    WNDCLASS_STYLES, WNDCLASSEXW, WS_MAXIMIZEBOX, WS_OVERLAPPEDWINDOW,
};
use windows::core::{PCWSTR, w};

const DEMO_CLASS: PCWSTR = w!("Meowody.GlassTrayMenuDemo");
const TIMER_AUTOOPEN: usize = 2;

static OPENING: AtomicBool = AtomicBool::new(false);

struct DemoState {
    visible: bool,
    dark: bool,
    reduced: bool,
    real_icon: bool,
    cursor_anchor: bool,
    icon_rect: Option<RECT>,
    edge: Option<Edge>,
    icon_art: Option<std::sync::Arc<MenuArtwork>>,
    icon_loaded: bool,
    last_action: String,
    toggle_count: u32,
    settings_opens: u32,
    about_opens: u32,
    diag_opens: u32,
    log_opens: u32,
    pump_ticks: u64,
    last_pump: Instant,
}

impl DemoState {
    fn new() -> Self {
        Self {
            visible: env_flag_default("MEOWODY_TRAY_VISIBLE", true),
            dark: std::env::var("MEOWODY_TRAY_THEME")
                .map(|v| !v.trim().eq_ignore_ascii_case("light"))
                .unwrap_or(true),
            reduced: env_flag("MEOWODY_GLASS_REDUCED") || env_flag("MEOWODY_TRAY_REDUCED"),
            real_icon: std::env::var("MEOWODY_TRAY_ICON")
                .map(|v| !v.trim().eq_ignore_ascii_case("fallback"))
                .unwrap_or(true),
            cursor_anchor: env_flag("MEOWODY_TRAY_CURSOR_ANCHOR"),
            icon_rect: std::env::var("MEOWODY_TRAY_ICON_RECT")
                .ok()
                .and_then(|s| parse_rect4(&s)),
            edge: match std::env::var("MEOWODY_TRAY_EDGE")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "bottom" => Some(Edge::Bottom),
                "top" => Some(Edge::Top),
                "left" => Some(Edge::Left),
                "right" => Some(Edge::Right),
                _ => None,
            },
            icon_art: None,
            icon_loaded: false,
            last_action: "none".into(),
            toggle_count: 0,
            settings_opens: 0,
            about_opens: 0,
            diag_opens: 0,
            log_opens: 0,
            pump_ticks: 0,
            last_pump: Instant::now(),
        }
    }
}

fn state() -> &'static Mutex<DemoState> {
    static S: OnceLock<Mutex<DemoState>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(DemoState::new()))
}

fn env_flag(name: &str) -> bool {
    match std::env::var(name) {
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            !(v.is_empty() || v == "0" || v == "false" || v == "off" || v == "no")
        }
        Err(_) => false,
    }
}

fn env_flag_default(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(_) => env_flag(name),
        Err(_) => default,
    }
}

fn parse_pair(s: &str) -> Option<(i32, i32)> {
    let parts: Vec<&str> = s.split(',').collect();
    if parts.len() != 2 {
        return None;
    }
    Some((parts[0].trim().parse().ok()?, parts[1].trim().parse().ok()?))
}

fn parse_rect4(s: &str) -> Option<RECT> {
    let parts: Vec<i32> = s.split(',').filter_map(|p| p.trim().parse::<i32>().ok()).collect();
    if parts.len() != 4 || parts[2] <= 0 || parts[3] <= 0 {
        return None;
    }
    Some(RECT {
        left: parts[0],
        top: parts[1],
        right: parts[0] + parts[2],
        bottom: parts[1] + parts[3],
    })
}

fn action_key(a: TrayMenuAction) -> &'static str {
    match a {
        TrayMenuAction::ToggleVisible => "toggle_visible",
        TrayMenuAction::OpenSettings => "open_settings",
        TrayMenuAction::OpenAbout => "open_about",
        TrayMenuAction::DumpDiagnostics => "diagnostics",
        TrayMenuAction::OpenLogFolder => "open_log_folder",
        TrayMenuAction::Quit => "quit",
    }
}

struct HostProxy;

impl TrayMenuHost for HostProxy {
    fn tray_menu_model(&mut self) -> TrayMenuModel {
        let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
        if !st.icon_loaded {
            st.icon_loaded = true;
            if st.real_icon
                && let Ok(exe) = std::env::current_exe()
                && let Some(ic) = extract_icon_from_exe(&exe.to_string_lossy())
                && ic.is_consistent()
            {
                st.icon_art = Some(std::sync::Arc::new(MenuArtwork {
                    width: ic.width,
                    height: ic.height,
                    rgba: ic.rgba,
                    accent: [0, 0, 0],
                }));
            }
        }
        TrayMenuModel {
            visible: st.visible,
            version: env!("CARGO_PKG_VERSION").to_string(),
            app_icon: st.icon_art.clone(),
        }
    }

    fn menu_reduced_motion(&mut self) -> bool {
        state().lock().map(|s| s.reduced).unwrap_or(false)
    }

    fn menu_is_dark(&mut self) -> bool {
        state().lock().map(|s| s.dark).unwrap_or(true)
    }

    fn menu_pump(&mut self) {
        let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        // 模拟宿主 20 Hz 渲染节拍：菜单打开期间由 menu_pump 驱动，验证媒体条不停帧。
        while now.duration_since(st.last_pump).as_millis() >= 50 {
            st.last_pump += std::time::Duration::from_millis(50);
            st.pump_ticks += 1;
        }
    }
}

struct DemoSubscriber {
    start: Instant,
}

impl tracing::Subscriber for DemoSubscriber {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct MsgVisitor(Option<String>);
        impl tracing::field::Visit for MsgVisitor {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = Some(format!("{value:?}"));
                }
            }
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "message" {
                    self.0 = Some(value.to_string());
                }
            }
        }
        let mut v = MsgVisitor(None);
        event.record(&mut v);
        let ms = self.start.elapsed().as_secs_f64() * 1000.0;
        println!(
            "[t={ms:>9.1}ms {:<5}] {}",
            event.metadata().level(),
            v.0.unwrap_or_default()
        );
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
    }
    fn enter(&self, _span: &tracing::span::Id) {}
    fn exit(&self, _span: &tracing::span::Id) {}
}

unsafe fn make_font(face: &str, px: f32, weight: u32) -> windows::Win32::Graphics::Gdi::HFONT {
    unsafe {
        let mut face_name = [0u16; 32];
        for (slot, unit) in face_name.iter_mut().zip(face.encode_utf16().take(31)) {
            *slot = unit;
        }
        let lf = LOGFONTW {
            lfHeight: -((px.round() as i32).max(1)),
            lfWeight: weight as i32,
            lfCharSet: DEFAULT_CHARSET,
            lfOutPrecision: OUT_DEFAULT_PRECIS,
            lfClipPrecision: CLIP_DEFAULT_PRECIS,
            lfQuality: ANTIALIASED_QUALITY,
            lfPitchAndFamily: DEFAULT_PITCH.0 | FF_DONTCARE.0,
            lfFaceName: face_name,
            ..Default::default()
        };
        CreateFontIndirectW(&lf)
    }
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | ((g as u32) << 8) | ((b as u32) << 16))
}

unsafe fn paint_demo(hwnd: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let dark = state().lock().map(|s| s.dark).unwrap_or(true);
        let (bg, fg) = if dark {
            (rgb(22, 26, 36), rgb(230, 236, 245))
        } else {
            (rgb(236, 239, 245), rgb(28, 38, 56))
        };
        let brush = windows::Win32::Graphics::Gdi::CreateSolidBrush(bg);
        FillRect(hdc, &rc, brush);
        let _ = windows::Win32::Graphics::Gdi::DeleteObject(HGDIOBJ(brush.0));

        let f = make_font("Microsoft YaHei UI", 16.0, 600);
        let old_f = SelectObject(hdc, HGDIOBJ(f.0));
        let old_bk = SetBkMode(hdc, TRANSPARENT);
        let old_c = SetTextColor(hdc, fg);
        let mut r1 = rc;
        r1.left += 20;
        r1.top += 14;
        r1.bottom = r1.top + 28;
        let mut line1: Vec<u16> = "Tray Menu Demo — 左键/右键点击此处打开菜单（T 换主题，V 切可见性）\0"
            .encode_utf16()
            .collect();
        DrawTextW(
            hdc,
            &mut line1,
            &mut r1,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );

        let (vis, last_a, tc) = state()
            .lock()
            .map(|s| (s.visible, s.last_action.clone(), s.toggle_count))
            .unwrap_or((true, "none".into(), 0));
        let f2 = make_font("Microsoft YaHei UI", 14.0, 400);
        SelectObject(hdc, HGDIOBJ(f2.0));
        let mut line2: Vec<u16> = format!(
            "模拟媒体条 visible={} | 上次动作={} | 切换次数={}\0",
            if vis { "true (显示中)" } else { "false (已隐藏)" },
            last_a,
            tc
        )
        .encode_utf16()
        .collect();
        r1.top += 36;
        r1.bottom = r1.top + 26;
        DrawTextW(
            hdc,
            &mut line2,
            &mut r1,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );

        SetTextColor(hdc, old_c);
        let _ = old_bk;
        let _ = SetBkMode(hdc, TRANSPARENT);
        SelectObject(hdc, old_f);
        let _ = DeleteObject(HGDIOBJ(f.0));
        let _ = DeleteObject(HGDIOBJ(f2.0));
        let _ = EndPaint(hwnd, &ps);
    }
}

fn default_icon_rect_for_monitor(hwnd: HWND) -> Option<RECT> {
    unsafe {
        use windows::Win32::Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
        };
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return None;
        }
        // 模拟任务栏托盘图标：贴在工作区外下方 6px 处（底部任务栏图标带）。
        let x = mi.rcWork.right - 180;
        let y = mi.rcWork.bottom + 6;
        Some(RECT {
            left: x,
            top: y,
            right: x + 32,
            bottom: y + 32,
        })
    }
}

fn open_and_run(hwnd: HWND) {
    if OPENING.swap(true, Ordering::SeqCst) {
        return;
    }
    let (icon_rect, edge) = {
        let st = state().lock().unwrap_or_else(|e| e.into_inner());
        let ir = if st.cursor_anchor {
            None
        } else {
            st.icon_rect.or_else(|| default_icon_rect_for_monitor(hwnd))
        };
        (ir, st.edge)
    };
    let fg_before = unsafe { GetForegroundWindow() };
    let pump_before = state().lock().map(|s| s.pump_ticks).unwrap_or(0);
    let t = Instant::now();
    let outcome = tray_menu::show_tray(&mut HostProxy, hwnd, icon_rect, edge);
    let elapsed_ms = t.elapsed().as_secs_f64() * 1000.0;
    let fg_after = unsafe { GetForegroundWindow() };
    let pump_after = state().lock().map(|s| s.pump_ticks).unwrap_or(0);
    let (picked, state_name) = match outcome {
        meowody_win::glass_menu::MenuOpenOutcome::Chosen(a) => (Some(a), "chosen"),
        meowody_win::glass_menu::MenuOpenOutcome::Cancelled => (None, "cancelled"),
        meowody_win::glass_menu::MenuOpenOutcome::Failed(reason) => {
            println!("demo failed reason={reason}");
            (None, "failed")
        }
    };

    println!(
        "demo result action={} outcome={state_name} show_returned_ms={elapsed_ms:.1} fg_before={:#x} fg_after={:#x} fg_same={} pump_ticks_delta={} cursor={:?}",
        picked.map(action_key).unwrap_or("none"),
        fg_before.0 as usize,
        fg_after.0 as usize,
        fg_before == fg_after,
        pump_after.wrapping_sub(pump_before),
        cursor_pos_str()
    );

    if let Some(a) = picked {
        let mut quit = false;
        {
            let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
            st.last_action = action_key(a).to_string();
            match a {
                TrayMenuAction::ToggleVisible => {
                    st.visible = !st.visible;
                    st.toggle_count += 1;
                    println!(
                        "demo action=toggle_visible visible={} count={}",
                        st.visible, st.toggle_count
                    );
                }
                TrayMenuAction::OpenSettings => {
                    st.settings_opens += 1;
                    println!("demo action=open_settings count={}", st.settings_opens);
                }
                TrayMenuAction::OpenAbout => {
                    st.about_opens += 1;
                    println!("demo action=open_about count={}", st.about_opens);
                }
                TrayMenuAction::DumpDiagnostics => {
                    st.diag_opens += 1;
                    println!("demo action=diagnostics count={}", st.diag_opens);
                }
                TrayMenuAction::OpenLogFolder => {
                    st.log_opens += 1;
                    println!("demo action=open_log_folder count={}", st.log_opens);
                }
                TrayMenuAction::Quit => {
                    quit = true;
                    println!("demo action=quit");
                }
            }
        }
        if quit {
            println!("demo exit reason=quit-action");
            OPENING.store(false, Ordering::SeqCst);
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return;
        }
    }
    OPENING.store(false, Ordering::SeqCst);
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
        let _ = UpdateWindow(hwnd);
    }
}

fn cursor_pos_str() -> String {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    format!("({},{})", p.x, p.y)
}

unsafe extern "system" fn demo_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                paint_demo(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_LBUTTONUP | WM_RBUTTONUP => {
                let _ = (wparam, lparam);
                open_and_run(hwnd);
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == TIMER_AUTOOPEN => {
                let _ = KillTimer(Some(hwnd), TIMER_AUTOOPEN);
                open_and_run(hwnd);
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let vk = wparam.0 as u16;
                if vk == VK_ESCAPE.0 {
                    println!("demo exit reason=esc-key");
                    let _ = DestroyWindow(hwnd);
                } else if vk == 0x54 {
                    let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
                    st.dark = !st.dark;
                    println!("demo theme={}", if st.dark { "dark" } else { "light" });
                    drop(st);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    let _ = UpdateWindow(hwnd);
                } else if vk == 0x56 {
                    let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
                    st.visible = !st.visible;
                    println!("demo external-visible={}", st.visible);
                } else if vk == 0x5D {
                    // v2.1：纯键盘打开托盘菜单（VK_APPS）。
                    println!("demo keyboard-open vk=0x5d");
                    open_and_run(hwnd);
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                println!("demo exit reason=close");
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

fn main() {
    let _ = tracing::subscriber::set_global_default(DemoSubscriber { start: Instant::now() });
    {
        let st = state().lock().unwrap_or_else(|e| e.into_inner());
        println!(
            "demo config theme={} visible={} reduced={} cursor_anchor={} icon_rect={:?} edge={:?} icon_mode={}",
            if st.dark { "dark" } else { "light" },
            st.visible,
            st.reduced,
            st.cursor_anchor,
            st.icon_rect,
            st.edge,
            if st.real_icon { "exe" } else { "fallback" }
        );
    }

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hinstance = match GetModuleHandleW(None) {
            Ok(h) => h,
            Err(e) => {
                println!("demo error: GetModuleHandleW failed: {e}");
                return;
            }
        };
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: WNDCLASS_STYLES(CS_HREDRAW.0 | CS_VREDRAW.0),
            lpfnWndProc: Some(demo_wndproc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: DEMO_CLASS,
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 {
            println!("demo error: RegisterClassExW failed");
            return;
        }
        let (px, py) = std::env::var("MEOWODY_TRAY_DEMO_POS")
            .ok()
            .and_then(|s| parse_pair(&s))
            .unwrap_or((160, 120));
        let (pw, ph) = std::env::var("MEOWODY_TRAY_DEMO_SIZE")
            .ok()
            .and_then(|s| parse_pair(&s))
            .unwrap_or((640, 220));
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            DEMO_CLASS,
            w!("Meowody 托盘菜单 Demo"),
            WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0 & !WS_MAXIMIZEBOX.0),
            px,
            py,
            pw,
            ph,
            None,
            None,
            Some(hinstance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                println!("demo error: CreateWindowExW failed: {e}");
                return;
            }
        };
        let mut wr = RECT::default();
        let _ = GetWindowRect(hwnd, &mut wr);
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        let _ = UpdateWindow(hwnd);
        println!(
            "demo ready pid={} hwnd={:#x} window=({},{})-({},{})",
            std::process::id(),
            hwnd.0 as usize,
            wr.left,
            wr.top,
            wr.right,
            wr.bottom
        );
        use std::io::Write as _;
        let _ = std::io::stdout().flush();

        if env_flag("MEOWODY_TRAY_AUTOOPEN") {
            let _ = SetTimer(Some(hwnd), TIMER_AUTOOPEN, 600, None);
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        println!("demo done");
    }
}
