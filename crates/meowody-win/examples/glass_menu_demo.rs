// SPDX-License-Identifier: GPL-3.0-only
//! 批次 4 demo：媒体条右键菜单「正在播放的小控制台」。
//!
//! 运行：
//! ```text
//! cargo run -p meowody-win --example glass_menu_demo
//! ```
//! 在窗口内**右键** → 弹出 348×321 的玻璃菜单（封面进度环 + 正在播放卡片 + 三键播放控制
//! + 设置… / 隐藏媒体条 / 退出 Meowody）。demo 内置一个 3 首曲目的「假播放器」：
//!   打开菜单期间按 50 ms 节拍推进进度，所以能直接验证切歌 / 播放暂停 / 进度 / 封面实时刷新。
//!
//! 交互：鼠标悬停 / 点击；键盘 ↑↓ 移动、←→ 切歌、Space 播放暂停、Enter 激活、Esc 关闭；
//! 点菜单外 / 失焦 / 右键取消也会关闭。`退出 Meowody` 结束 demo。
//!
//! 诊断环境变量：
//! * `MEOWODY_GLASS_THEME=dark|light` —— 覆盖主题（默认跟随系统）；
//! * `MEOWODY_GLASS_REDUCED=1` —— 模拟「减少动效」（即时显隐、无位移）；
//! * `MEOWODY_GLASS_FORCE_SOLID=1` —— 强制实底降级（模拟毛玻璃不可用）；
//! * `MEOWODY_GLASS_FREEZE=1` —— 冻结进度（截图对齐稿面 02:18 用）；
//! * `MEOWODY_GLASS_POS_MS=138000` —— 初始进度毫秒；
//! * `MEOWODY_GLASS_NO_PLAYBACK_CAPS=1` —— 模拟三项播放能力都不可用（禁用态 / 焦点跳过）。
//! * `MEOWODY_GLASS_DEMO_STATE=empty|long` —— 兜底态：无曲目 / 长标题 + 空歌手 + 无封面。
//!
//! 输出：`tracing` 日志（极简内置订阅器）打到 stdout；另有 `demo ...` 行给出动作、状态、
//! 进程 WorkingSet 与 `show()` 往返耗时。

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use meowody_win::glass_menu::{self, GlassMenuAction, MenuArtwork, MenuHost, MenuModel, MenuOpenOutcome};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CLIP_DEFAULT_PRECIS,
    CreateCompatibleDC, CreateDIBSection, CreateFontIndirectW, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_LEFT,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, EndPaint, FF_DONTCARE, FW_MEDIUM,
    FW_SEMIBOLD, HDC, HFONT, HGDIOBJ, InvalidateRect, PAINTSTRUCT, SRCCOPY, SelectObject, SetBkMode, SetTextColor,
    TRANSPARENT, UpdateWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
    GetForegroundWindow, GetMessageW, GetWindowRect, IDC_ARROW, LoadCursorW, MSG, PostQuitMessage, RegisterClassExW,
    SW_SHOWNORMAL, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND,
    WM_KEYDOWN, WM_PAINT, WM_RBUTTONUP, WNDCLASS_STYLES, WNDCLASSEXW, WS_MAXIMIZEBOX, WS_OVERLAPPEDWINDOW,
};
use windows::core::{PCWSTR, w};

const DEMO_CLASS: PCWSTR = w!("Meowody.GlassMenuDemo");

// ---------------------------------------------------------------------------
// 假播放器状态
// ---------------------------------------------------------------------------

struct Track {
    title: &'static str,
    artist: &'static str,
    duration_ms: u64,
}

/// 三首曲目（第一首对齐稿面：夜航 / 青屿 / 04:32，初始 02:18）。
const TRACKS: [Track; 3] = [
    Track {
        title: "夜航",
        artist: "青屿",
        duration_ms: 272_400,
    },
    Track {
        title: "星河入梦",
        artist: "林间电台",
        duration_ms: 215_000,
    },
    Track {
        title: "晚风信件",
        artist: "白露",
        duration_ms: 198_500,
    },
];

struct DemoState {
    track: usize,
    playing: bool,
    position_ms: u64,
    last_tick: Instant,
    dark: bool,
    reduced: bool,
    freeze: bool,
    caps_playback: bool,
    state: String,
    artwork: Option<MenuArtwork>,
    last_action: Option<GlassMenuAction>,
    actions: u32,
    settings_opens: u32,
    hidden_events: u32,
}

impl DemoState {
    fn new() -> Self {
        let env_theme = std::env::var("MEOWODY_GLASS_THEME")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let dark = match env_theme.as_str() {
            "dark" => true,
            "light" => false,
            _ => meowody_win::is_dark_theme(),
        };
        let pos = std::env::var("MEOWODY_GLASS_POS_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(138_000);
        Self {
            track: 0,
            playing: true,
            position_ms: pos,
            last_tick: Instant::now(),
            dark,
            reduced: env_flag("MEOWODY_GLASS_REDUCED"),
            freeze: env_flag("MEOWODY_GLASS_FREEZE"),
            caps_playback: !env_flag("MEOWODY_GLASS_NO_PLAYBACK_CAPS"),
            state: std::env::var("MEOWODY_GLASS_DEMO_STATE")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase(),
            artwork: Some(make_cover()),
            last_action: None,
            actions: 0,
            settings_opens: 0,
            hidden_events: 0,
        }
    }

    fn model(&self) -> MenuModel {
        let t = &TRACKS[self.track];
        let base = MenuModel {
            has_session: true,
            playing: self.playing,
            title: t.title.to_string(),
            artist: t.artist.to_string(),
            position_ms: self.position_ms,
            duration_ms: t.duration_ms,
            has_duration: true,
            can_previous: self.caps_playback,
            can_toggle: self.caps_playback,
            can_next: self.caps_playback,
            artwork: self.artwork.clone(),
            hotkeys_enabled: env_flag("MEOWODY_GLASS_HOTKEYS"),
        };
        match self.state.as_str() {
            // 无曲目：无会话、无时长、三项播放能力全不可用（操作行仍可用）。
            "empty" => MenuModel {
                has_session: false,
                playing: false,
                title: String::new(),
                artist: String::new(),
                position_ms: 0,
                duration_ms: 0,
                has_duration: false,
                can_previous: false,
                can_toggle: false,
                can_next: false,
                artwork: None,
                hotkeys_enabled: env_flag("MEOWODY_GLASS_HOTKEYS"),
            },
            // 长标题 + 空歌手 + 无封面：标题截断加 …、歌手行隐藏、封面占位。
            "long" => MenuModel {
                title: "在很长很长的夜晚里我们沿着海岸线一直走到天亮才终于看见灯塔的光（现场版）".into(),
                artist: String::new(),
                artwork: None,
                ..base
            },
            _ => base,
        }
    }

    /// 按真实时间推进进度；到头自动切下一首（循环）。
    fn advance(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.last_tick).as_millis() as u64;
        self.last_tick = now;
        if !self.playing || self.freeze {
            return;
        }
        self.position_ms = self.position_ms.saturating_add(dt);
        let dur = TRACKS[self.track].duration_ms;
        if self.position_ms >= dur {
            self.position_ms = 0;
            self.track = (self.track + 1) % TRACKS.len();
        }
    }

    fn apply(&mut self, action: GlassMenuAction) {
        self.advance(Instant::now());
        self.last_action = Some(action);
        self.actions += 1;
        match action {
            GlassMenuAction::Previous => {
                if self.position_ms > 3_000 {
                    self.position_ms = 0;
                } else {
                    self.track = (self.track + TRACKS.len() - 1) % TRACKS.len();
                    self.position_ms = 0;
                }
            }
            GlassMenuAction::Next => {
                self.track = (self.track + 1) % TRACKS.len();
                self.position_ms = 0;
            }
            GlassMenuAction::TogglePlayPause => {
                self.playing = !self.playing;
            }
            GlassMenuAction::OpenSettings => {
                self.settings_opens += 1;
                println!("demo settings_opened count={}", self.settings_opens);
            }
            GlassMenuAction::HideMediaBar => {
                self.hidden_events += 1;
                println!("demo hide_media_bar count={}", self.hidden_events);
            }
            GlassMenuAction::Quit => {
                println!("demo quit");
                unsafe {
                    PostQuitMessage(0);
                }
            }
        }
        println!(
            "demo action={} track={} playing={} pos_ms={} actions={}",
            action_name(action),
            self.track,
            self.playing,
            self.position_ms,
            self.actions
        );
    }
}

static STATE: OnceLock<Mutex<DemoState>> = OnceLock::new();

fn state() -> &'static Mutex<DemoState> {
    STATE.get_or_init(|| Mutex::new(DemoState::new()))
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

fn action_name(a: GlassMenuAction) -> &'static str {
    match a {
        GlassMenuAction::Previous => "previous",
        GlassMenuAction::TogglePlayPause => "toggle_play_pause",
        GlassMenuAction::Next => "next",
        GlassMenuAction::OpenSettings => "open_settings",
        GlassMenuAction::HideMediaBar => "hide_media_bar",
        GlassMenuAction::Quit => "quit",
    }
}

/// 宿主代理：每次回调短暂锁 `STATE`，绝不在 `show()` 期间持锁（否则同一线程的
/// WM_PAINT 里 `paint_demo` 再锁会死锁）。
struct HostProxy;

impl MenuHost for HostProxy {
    fn menu_model(&mut self) -> MenuModel {
        let st = state().lock().unwrap_or_else(|e| e.into_inner());
        st.model()
    }
    fn menu_tick(&mut self) {
        let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
        st.advance(Instant::now());
    }
    fn menu_action(&mut self, action: GlassMenuAction) {
        let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
        st.apply(action);
    }
    fn menu_reduced_motion(&mut self) -> bool {
        state().lock().unwrap_or_else(|e| e.into_inner()).reduced
    }
    fn menu_is_dark(&mut self) -> bool {
        state().lock().unwrap_or_else(|e| e.into_inner()).dark
    }
}

// ---------------------------------------------------------------------------
// 封面：程序生成的 96×96 夜空（月亮 + 星星 + 山脊 + 湖面），对齐稿面「夜航」配色
// ---------------------------------------------------------------------------

fn make_cover() -> MenuArtwork {
    let n = 96usize;
    let mut rgba = vec![0u8; n * n * 4];
    let (mut sr, mut sg, mut sb) = (0f64, 0f64, 0f64);
    for y in 0..n {
        for x in 0..n {
            let fx = x as f32 / (n - 1) as f32;
            let fy = y as f32 / (n - 1) as f32;
            // 夜空：上深下浅的蓝 + 左上青绿光。
            let mut r = 9.0 + 16.0 * fy + 8.0 * (1.0 - fx) * fy;
            let mut g = 16.0 + 28.0 * fy;
            let mut b = 40.0 + 42.0 * fy + 10.0 * fx;
            let glow = (-(((fx - 0.25) * 2.0).powi(2) + ((fy - 0.18) * 2.0).powi(2)) * 5.0).exp();
            g += 34.0 * glow;
            b += 30.0 * glow;
            // 月亮。
            let (mx, my, mr) = (0.70f32, 0.27f32, 0.155f32);
            let dm = ((fx - mx).powi(2) + (fy - my).powi(2)).sqrt();
            if dm < mr {
                let edge = ((mr - dm) / 0.012).clamp(0.0, 1.0);
                r += (250.0 - r) * edge;
                g += (244.0 - g) * edge;
                b += (214.0 - b) * edge;
                for (cx, cy, cr) in [(0.66f32, 0.22f32, 0.028f32), (0.75, 0.30, 0.020), (0.68, 0.31, 0.015)] {
                    let dc = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
                    if dc < cr {
                        let k = (1.0 - dc / cr).clamp(0.0, 1.0) * 0.18;
                        r -= 18.0 * k;
                        g -= 20.0 * k;
                        b -= 26.0 * k;
                    }
                }
            }
            // 星星。
            for (sx, sy) in [
                (0.14f32, 0.10f32),
                (0.42, 0.08),
                (0.52, 0.20),
                (0.86, 0.12),
                (0.30, 0.24),
                (0.90, 0.36),
                (0.08, 0.30),
            ] {
                let ds = ((fx - sx).powi(2) + (fy - sy).powi(2)).sqrt();
                if ds < 0.014 {
                    let k = 1.0 - ds / 0.014;
                    r += 160.0 * k;
                    g += 170.0 * k;
                    b += 180.0 * k;
                }
            }
            // 山脊剪影。
            let ridge = 0.62 + 0.08 * (fx * 7.0).sin() + 0.045 * (fx * 17.0 + 1.3).sin();
            if fy > ridge {
                let k = (0.72 + 0.20 * (1.0 - ((fy - ridge) / 0.2).clamp(0.0, 1.0))).clamp(0.0, 1.0);
                r += (9.0 - r) * k;
                g += (18.0 - g) * k;
                b += (40.0 - b) * k;
            }
            // 湖面（底部）。
            if fy > 0.84 {
                let t = ((fy - 0.84) / 0.16).clamp(0.0, 1.0);
                r += (20.0 + 8.0 * (1.0 - t) - r) * 0.8;
                g += (46.0 + 16.0 * (1.0 - t) - g) * 0.8;
                b += (86.0 + 24.0 * (1.0 - t) - b) * 0.8;
            }
            let idx = (y * n + x) * 4;
            let (r8, g8, b8) = (
                r.clamp(0.0, 255.0) as u8,
                g.clamp(0.0, 255.0) as u8,
                b.clamp(0.0, 255.0) as u8,
            );
            rgba[idx] = r8;
            rgba[idx + 1] = g8;
            rgba[idx + 2] = b8;
            rgba[idx + 3] = 255;
            sr += r8 as f64;
            sg += g8 as f64;
            sb += b8 as f64;
        }
    }
    let count = (n * n) as f64;
    MenuArtwork {
        width: n as u32,
        height: n as u32,
        rgba,
        accent: [
            (sr / count).clamp(0.0, 255.0) as u8,
            (sg / count).clamp(0.0, 255.0) as u8,
            (sb / count).clamp(0.0, 255.0) as u8,
        ],
    }
}

// ---------------------------------------------------------------------------
// 极简 tracing 订阅器：把 glass_menu 的 info! 打到 stdout（不引入 tracing-subscriber 依赖）
// ---------------------------------------------------------------------------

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
    }
    fn enter(&self, _span: &tracing::span::Id) {}
    fn exit(&self, _span: &tracing::span::Id) {}
}

// ---------------------------------------------------------------------------
// 进程 WorkingSet（MB）：记录「开菜单前后」的内存变化
// ---------------------------------------------------------------------------

fn working_set_mb() -> f64 {
    unsafe {
        let mut pmc = PROCESS_MEMORY_COUNTERS {
            cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb).is_ok() {
            pmc.WorkingSetSize as f64 / (1024.0 * 1024.0)
        } else {
            0.0
        }
    }
}

// ---------------------------------------------------------------------------
// 绘制 demo 背景：深色渐变 + 3 个彩色光晕，让玻璃模糊「有东西可透」
// ---------------------------------------------------------------------------

unsafe fn make_font(face: &str, px: f32, weight: u32) -> HFONT {
    unsafe {
        let units: Vec<u16> = face.encode_utf16().take(31).collect();
        let mut face_name = [0u16; 32];
        face_name[..units.len()].copy_from_slice(&units);
        let lf = windows::Win32::Graphics::Gdi::LOGFONTW {
            lfHeight: -((px.round() as i32).max(1)),
            lfWeight: weight as i32,
            lfCharSet: DEFAULT_CHARSET,
            lfOutPrecision: windows::Win32::Graphics::Gdi::OUT_DEFAULT_PRECIS,
            lfClipPrecision: CLIP_DEFAULT_PRECIS,
            lfQuality: ANTIALIASED_QUALITY,
            lfPitchAndFamily: DEFAULT_PITCH.0 | FF_DONTCARE.0,
            lfFaceName: face_name,
            ..Default::default()
        };
        CreateFontIndirectW(&lf)
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_line(hdc: HDC, font: HFONT, color: COLORREF, text: &str, x: i32, y: i32, w: i32, h: i32) {
    unsafe {
        let old = SelectObject(hdc, HGDIOBJ(font.0));
        SetTextColor(hdc, color);
        let mut buf: Vec<u16> = text.encode_utf16().collect();
        let mut rc = RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        };
        DrawTextW(
            hdc,
            &mut buf,
            &mut rc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        SelectObject(hdc, old);
    }
}

fn fmt_time(ms: u64) -> String {
    let s = ms / 1000;
    format!("{:02}:{:02}", s / 60, s % 60)
}

unsafe fn paint_demo(hwnd: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let w = rc.right.max(1);
        let h = rc.bottom.max(1);

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            bmiColors: [Default::default()],
        };
        let mut bits: *mut c_void = null_mut();
        let hbmp = match CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(b) => b,
            Err(_) => {
                let _ = EndPaint(hwnd, &ps);
                return;
            }
        };
        if !bits.is_null() {
            let px = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize);
            let fw = w as f32;
            let fh = h as f32;
            for y in 0..h {
                for x in 0..w {
                    let fx = x as f32 / fw;
                    let fy = y as f32 / fh;
                    // 深蓝紫底。
                    let mut r = 10.0 + 20.0 * fx + 6.0 * fy;
                    let mut g = 14.0 + 10.0 * fx + 14.0 * fy;
                    let mut b = 34.0 + 34.0 * fx + 22.0 * fy;
                    // 青色光晕（右上）。
                    let d1 = ((fx - 0.80) * 1.7).powi(2) + ((fy - 0.08) * 1.0).powi(2);
                    let g1 = (-d1 * 4.5).exp();
                    r += 25.0 * g1;
                    g += 130.0 * g1;
                    b += 140.0 * g1;
                    // 玫红光晕（左下）。
                    let d2 = ((fx - 0.08) * 1.5).powi(2) + ((fy - 1.02) * 1.0).powi(2);
                    let g2 = (-d2 * 4.0).exp();
                    r += 140.0 * g2;
                    g += 32.0 * g2;
                    b += 78.0 * g2;
                    // 暖金光晕（中部偏左）。
                    let d3 = ((fx - 0.42) * 2.2).powi(2) + ((fy - 0.58) * 1.7).powi(2);
                    let g3 = (-d3 * 8.0).exp();
                    r += 80.0 * g3;
                    g += 56.0 * g3;
                    b += 16.0 * g3;
                    let rr = r.clamp(0.0, 255.0) as u32;
                    let gg = g.clamp(0.0, 255.0) as u32;
                    let bb = b.clamp(0.0, 255.0) as u32;
                    px[(y * w + x) as usize] = 0xFF00_0000 | (rr << 16) | (gg << 8) | bb;
                }
            }

            let mem = CreateCompatibleDC(Some(hdc));
            let old = SelectObject(mem, HGDIOBJ(hbmp.0));
            SetBkMode(mem, TRANSPARENT);

            let title_font = make_font("Microsoft YaHei UI", 20.0, FW_SEMIBOLD.0);
            let body_font = make_font("Microsoft YaHei UI", 12.5, FW_MEDIUM.0);
            let small_font = make_font("Microsoft YaHei UI", 11.0, FW_MEDIUM.0);

            draw_line(
                mem,
                title_font,
                rgb(244, 246, 250),
                "Meowody · 媒体条右键菜单",
                30,
                18,
                560,
                34,
            );
            draw_line(
                mem,
                body_font,
                rgb(186, 198, 222),
                "右键此窗口弹出菜单 · ↑↓ 移动 · ←→ 切歌 · Space 播放/暂停 · Enter 激活 · Esc 关闭",
                30,
                56,
                600,
                24,
            );
            let st = state().lock().unwrap_or_else(|e| e.into_inner());
            let t = &TRACKS[st.track];
            let state_line = format!(
                "状态：{} · {} — {} · {} / {} · 曲目 {}/{}",
                if st.playing { "正在播放" } else { "已暂停" },
                t.title,
                t.artist,
                fmt_time(st.position_ms),
                fmt_time(t.duration_ms),
                st.track + 1,
                TRACKS.len()
            );
            let last_line = match st.last_action {
                Some(a) => format!(
                    "上次选择：{}（{}） · 动作 {} 次 · 设置 {} 次 · 隐藏 {} 次",
                    a.label(),
                    action_name(a),
                    st.actions,
                    st.settings_opens,
                    st.hidden_events
                ),
                None => "上次选择：—（右键试一下）".to_string(),
            };
            let env_line = format!(
                "批次 4 · 主题={} · 减少动效={} · 实底={}",
                if st.dark { "dark" } else { "light" },
                st.reduced,
                env_flag("MEOWODY_GLASS_FORCE_SOLID")
            );
            drop(st);
            draw_line(mem, body_font, rgb(140, 214, 236), &state_line, 30, 88, 580, 24);
            draw_line(mem, body_font, rgb(140, 214, 236), &last_line, 30, 118, 580, 24);
            draw_line(mem, small_font, rgb(120, 132, 162), &env_line, 30, 150, 580, 20);

            let _ = BitBlt(hdc, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY);
            SelectObject(mem, old);
            let _ = DeleteObject(HGDIOBJ(title_font.0));
            let _ = DeleteObject(HGDIOBJ(body_font.0));
            let _ = DeleteObject(HGDIOBJ(small_font.0));
            let _ = DeleteObject(HGDIOBJ(hbmp.0));
            let _ = DeleteDC(mem);
        } else {
            let _ = DeleteObject(HGDIOBJ(hbmp.0));
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | ((g as u32) << 8) | ((b as u32) << 16))
}

// ---------------------------------------------------------------------------
// 窗口过程
// ---------------------------------------------------------------------------

unsafe fn open_glass_at(hwnd: HWND, x: i32, y: i32) {
    unsafe {
        let ws_before = working_set_mb();
        let fg_before = GetForegroundWindow();
        println!(
            "demo rclick client=({x},{y}) fg_before={:#x} ws_before={ws_before:.1}MB",
            fg_before.0 as usize
        );
        let t = Instant::now();
        let mut host = HostProxy;
        let outcome = glass_menu::show(&mut host, hwnd, x, y);
        let elapsed = t.elapsed().as_secs_f64() * 1000.0;
        let ws_after = working_set_mb();
        let fg_after = GetForegroundWindow();
        let (action, state) = match outcome {
            MenuOpenOutcome::Chosen(a) => (Some(a), "chosen"),
            MenuOpenOutcome::Cancelled => (None, "cancelled"),
            MenuOpenOutcome::Failed(reason) => {
                println!("demo failed reason={reason}");
                (None, "failed")
            }
        };
        println!(
            "demo result action={} outcome={state} show_returned_ms={elapsed:.1} fg_after={:#x} fg_same={} ws_after={ws_after:.1}MB ws_delta={:+.1}MB",
            action.map(action_name).unwrap_or("none"),
            fg_after.0 as usize,
            fg_after == fg_before,
            ws_after - ws_before
        );
        let _ = InvalidateRect(Some(hwnd), None, false);
        let _ = UpdateWindow(hwnd);
    }
}

unsafe extern "system" fn demo_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                paint_demo(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_RBUTTONUP => {
                let x = (lparam.0 as u16) as i16 as i32;
                let y = ((lparam.0 >> 16) as u16) as i16 as i32;
                open_glass_at(hwnd, x, y);
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let vk = wparam.0 as u16;
                if vk == VK_ESCAPE.0 {
                    println!("demo exit reason=esc-key");
                    let _ = DestroyWindow(hwnd);
                } else if vk == 0x5D {
                    // v2.1：纯键盘打开右键菜单（VK_APPS），光标移到窗口中心。
                    let mut rc = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rc);
                    let x = rc.right / 2;
                    let y = rc.bottom / 2;
                    let mut pt = POINT { x, y };
                    let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut pt);
                    let _ = windows::Win32::UI::WindowsAndMessaging::SetCursorPos(pt.x, pt.y);
                    println!("demo keyboard-open vk=0x5d");
                    open_glass_at(hwnd, x, y);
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
    // 初始化假播放器（读环境变量）。
    {
        let st = state().lock().unwrap_or_else(|e| e.into_inner());
        println!(
            "demo config theme={} reduced={} freeze={} pos_ms={} caps_playback={} force_solid={}",
            if st.dark { "dark" } else { "light" },
            st.reduced,
            st.freeze,
            st.position_ms,
            st.caps_playback,
            env_flag("MEOWODY_GLASS_FORCE_SOLID")
        );
    }

    unsafe {
        // 与主程序 manifest 一致的 Per-Monitor-V2（已由 manifest 设置时返回错误，忽略）。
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
        // 640×300 普通顶层窗口；放在 (160,120) —— 右键点在中上部时菜单有相当一部分压在
        // 渐变/光晕背景上，能直观看到「透出桌面并模糊」。
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            DEMO_CLASS,
            w!("Meowody 媒体条菜单 Demo"),
            WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0 & !WS_MAXIMIZEBOX.0),
            160,
            120,
            640,
            300,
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
            wr.bottom,
        );

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        println!("demo done");
    }
}
