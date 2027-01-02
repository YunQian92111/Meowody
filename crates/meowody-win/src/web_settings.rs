// SPDX-License-Identifier: GPL-3.0-only
//! 批次 3：WebView2 设置窗口（内嵌 `assets/web_settings.html`）——**默认设置窗口**。
//!
//! `crates/meowody-app/src/session.rs` 的 `open_settings()` 默认调用本模块 [`show`]；失败
//! （例如 WebView2 Runtime 缺失）则回退到原生 `SettingsWindow`。回退开关：
//! `MEOWODY_SETTINGS_WEBVIEW=0` 强制使用旧的原生设置窗口。
//!
//! 批次 3 的窗口形态（替换批 1 的 `WS_OVERLAPPEDWINDOW` 系统标题栏 + 系统边框）：
//! - 无边框圆角窗：`WM_NCCALCSIZE` 返回 0 去掉系统边框；DWM `DWMWA_WINDOW_CORNER_PREFERENCE`
//!   圆角 + `DWMWA_USE_IMMERSIVE_DARK_MODE` 深色属性；客户区铺满整个窗口，页面自绘标题栏。
//! - 拖拽 / 边缘缩放由页面发起：页面发 `{"type":"window", ...}`，Rust 用
//!   `ReleaseCapture` + `SendMessageW(WM_NCLBUTTONDOWN, HTCAPTION|HTLEFT…)` 进入系统原生
//!   移动/缩放循环（WebView2 子窗口覆盖整个客户区，父窗口收不到 `WM_NCHITTEST`）。
//! - 最小化 / 最大化 / 关闭 / 双击标题栏切换最大化 走 `SW_MINIMIZE` / `SW_MAXIMIZE` /
//!   `SW_RESTORE` / `DestroyWindow`。
//! - 主题跟随：`SettingsShared` 修订号变化（500 ms `SetTimer` 轮询）或系统深浅色变化
//!   （`theme=auto`）→ 同步 DWM 属性、控制器默认背景色，并向页面下发最新 state（`meta.theme`）。
//!
//! 设计要点
//! - **UI 线程限定**：窗口、WebView2 控制器与回调都在调用 [`show`] 的同一线程（主消息循环）上；
//!   [`WebSettingsWindow`] 内含 `HWND`，不实现 `Send`/`Sync`。
//! - **避免白闪（实测修正后的时序）**：`CreateWindowExW` 后立即（在创建 WebView2 环境/控制器**之前**）
//!   `ShowWindow(SW_SHOWNORMAL)` + `SetForegroundWindow`。窗口类背景刷与 WebView2 控制器默认背景色都用
//!   与页面一致的深/浅主题底色，所以从窗口出现到页面首帧之间看到的是主题底色，不是白屏。
//!   原因：实测本 demo 若在创建环境/控制器期间保持窗口隐藏，之后导航永远不提交（详见 NOTES §3.3 / §10.1；
//!   最小的独立 probe 未能复现，属本路径的规避措施，不是 WebView2 的普遍规律）。
//!   页面脚本在双 `requestAnimationFrame` 之后仍会发 `{type:"ready"}`，Rust 记录 `ready_ms` 并回发 state。
//! - **内部等待泵**：[`show`] 内等待环境/控制器创建回调（COM 异步，靠消息泵派发）时使用
//!   [`wait_for_result`]：只泵当前线程的消息；`hwnd == NULL` 的线程消息（如全局热键 `WM_HOTKEY`）
//!   原样 `PostMessageW` 回队列、`WM_QUIT` 则 `PostQuitMessage` 后中止，绝不吞掉；其余窗口消息
//!   `TranslateMessage` + `DispatchMessageW`（宿主 wndproc 都是「只入队、快返回」，不会重入 `show()`）。
//! - **关闭**：标题栏 X → `WM_CLOSE` → `DestroyWindow` → `WM_DESTROY` 里摘除事件回调、`controller.Close()`、
//!   释放 state。不调用 `PostQuitMessage`，不影响宿主主循环；之后 `is_alive() == false`，宿主重新
//!   `show()` 得到全新窗口。
//! - **COM 公寓**：主线程此前没有显式 `CoInitializeEx`（`tray-icon`/`muda` 不需要 COM）。
//!   [`show`] 首次调用时把 UI 线程初始化为 STA（`COINIT_APARTMENTTHREADED`）；若主线程已是 MTA
//!   则返回 [`WebSettingsError::Create`] 让宿主回退原生设置窗。初始化成功的 STA 不配对 `CoUninitialize`
//!   （UI 线程与进程同寿，这是 Win32 桌面程序的常见做法）。
//! - **测试钩子**：`MEOWODY_WEBVIEW_FORCE_MISSING=1` → [`show`] 返回
//!   [`WebSettingsError::RuntimeUnavailable`]（无需卸载 Runtime 即可验证回退路径）。
//!   `MEOWODY_WEBVIEW_DEBUG_PORT=9222` → 以 `--remote-debugging-port=9222` 启动 WebView2 并打开
//!   DevTools（仅此时允许）；供 CDP 自动化 E2E。生产默认不开。
//!
//! 消息协议（页面 ↔ Rust，均经 `window.chrome.webview.postMessage` / `PostWebMessageAsJson`，JSON；
//! 批 3 = protocol 2）：
//! - 页面 → Rust：
//!   - `{"type":"ready","page_ms":123}`：首帧已布局绘制完成；Rust 记录 `ready_ms`、下发 state，
//!     并在窗口仍不可见时兜底补一次 `ShowWindow`（正常路径在 `show()` 第 3 步已显示）。
//!   - `{"type":"set","key":K,"value":V}`：`theme`（"auto"|"dark"|"light"）、
//!     `background_material`（"transparent"|"frosted"）、`settings_backdrop`
//!     （"glass"|"frosted"|"opaque"）、`keep_when_idle`（bool）、
//!     `avoid_icons`（bool）、`hover_time`（bool → `config.lyrics.hover_time`，批次 6）；
//!     批次 8 歌词页：`lyrics_*` 键经纯函数 [`apply_lyrics_set`] 在配置副本上校验，失败
//!     （类型不对 / 未知值 / 未知键）回 `reason:"reject"` 且不改真实配置。键一览
//!     （`state.config` 同名键回读，全部来自 `config.lyrics`）：
//!     `lyrics_enabled`（bool）、`lyrics_offline`（bool）、`lyrics_conversion`
//!     （"none"|"simplified"|"traditional"）、`lyrics_filter_credits`（bool）、
//!     `lyrics_filter_placeholders`（bool）、`lyrics_hide_kana`（bool）、
//!     `lyrics_hide_brackets`（bool）、`lyrics_cache_no_lyrics`（bool）、
//!     `lyrics_karaoke_enabled`（bool）、`lyrics_feather_percent`（整数百分比吸附到
//!     0/5/10/15/20/30/50 最近档，并列取较小档，越界夹到 0/50，非整数拒绝）、
//!     `lyrics_lit_color` / `lyrics_rest_color`（white|warm-gold|sky-blue|rose|mint|black|
//!     warm-orange|coral|lavender|lime|cream|mist-blue，十二色；批次 8 解耦后不再有 theme 档，
//!     取值集合由 `LyricColorPreset::parse` 单一来源决定）、
//!     `lyrics_lit_opacity` / `lyrics_rest_opacity`（整数只接受
//!     100/90/80/70/60/50/30 → 绝对百分比；其它值拒绝，不夹取）、`lyrics_alignment`
//!     （left|center|right）、`lyrics_center_last_only`（bool）、`lyrics_animate_centering`（bool）。
//!     v2.8.0 歌词升级 v15 追加（同为 `lyrics_*`，复用同一 `apply_lyrics_set` 校验层）：
//!     `lyrics_source_netease` / `lyrics_source_qq` / `lyrics_source_kugou` / `lyrics_source_soda`（bool，
//!     读写 `config.lyrics.sources.enabled`，写回时只保留合法来源 ID、去重并按
//!     netease→qq→kugou→soda 稳定排序）、`lyrics_prefer_word_by_word`（bool）、
//!     `lyrics_online_rule`（default|sequential|parallel_ordered|parallel_first_available，非法值拒绝）、
//!     `lyrics_source_priority`（字符串，逗号分隔来源 ID；去空白/小写/去重/只保留合法 ID，空 = 清空）、
//!     `lyrics_pipeline_v2`（bool，本地灰度开关）、`lyrics_local_directories`（字符串，按换行或分号
//!     拆分为本地歌词目录列表；trim/去空/去重，不校验目录是否存在，空 = 清空）、`lyrics_local_mode`
//!     （disabled|fallback_only|first）、`lyrics_bilingual_coexist`（bool → 译文与音译并存）、
//!     `lyrics_retry_budget`（整数 0..=10；非整数 → `not_an_integer`，越界 → `not_a_level`，不夹取）。
//!   - `{"type":"window","action":"minimize|maximize|toggle_maximize|close|drag|resize","edge":"left|right|top|bottom|top-left|top-right|bottom-left|bottom-right"}`：
//!     自绘标题栏的窗口控制。
//!   - `{"type":"retry_save"}`：保存失败后点「重试」。
//!   - `{"type":"reset_page","page":"appearance"}`：外观页「恢复默认」——一次 update 复位外观相关字段
//!     （`theme` / `lyrics.hover_time` / `background.material` / `background.keep_when_idle` /
//!     `avoid_icons` / `media_bar` / `settings_backdrop`）。
//!     `page:"lyrics"`（批次 8；v2.1 B3 起含 `motion`）：只复位歌词页字段（`enabled` / `offline` /
//!     `conversion` / `text` / `karaoke` / `layout` / `cache_no_lyrics` / `motion` →
//!     `LyricsConfig::default()`；v15 起还复位 `sources` / `local.mode` / `bilingual` /
//!     `retry_budget` / `pipeline_v2`），不动 `spacing`（布局页）、`hover_time`（外观页）与
//!     `local.directories`（用户手工维护的本地歌词目录，属于数据，不随「重置歌词页」清空）。
//!     `page:"layout"` 只复位 `lyric_cur_epx` + `spacing`。
//!   - `{"type":"hotkeys_retry"}`（v2.1 B3）：快捷键页「重新尝试注册」→ `SettingsAction::RetryHotkeys`。
//!   - `{"type":"close"}`：页面请求关闭（v2.1 B3 起页面 Esc 不再触发，只保留协议兼容；关窗由标题栏 ✕ / Alt+F4）。
//! - Rust → 页面：`{"type":"state","reason":"ready|navigation_completed|apply|reject|unknown_message|revision|hotkeys_retry",
//!   "config":{theme,background_material,settings_backdrop,keep_when_idle,avoid_icons,hover_time,
//!     media_bar_cover_glow,media_bar_scene,...}（`media_bar_scene` 恒为
//!     "stillwater"，只读，供诊断摘要使用）,
//!   "meta":{runtime_version,theme,theme_mode,version,build_version,debug_port,protocol:2,
//!     edge,direction_label,vertical,reduce_motion,high_contrast,hotkey_status,hotkeys_registered,hotkeys_total},
//!   "effective":{...单一生效真源（LyricEffective / SpectrumEffective / 自动柔罩与对比度 / 背景参数 / 行过渡时长）...},
//!   "save":{"state":"saved|saving|failed","message":null|"..."}}`。
//!   每次 `set` 都经 `SettingsShared::update(|c| ...)` 写回真实配置，随后回发最新真值；
//!   页面只有在收到 state 后才把「正在应用」变为「已同步」。
//!   主循环在 `SAVE_DEBOUNCE`（1 s）后写盘，并通过 `SaveState` / 修订号变化把
//!   「保存中 → 已自动保存 / 保存失败」推给页面。
//! - 日志（`tracing::info!`，前缀 `web_settings`）：`show_begin` / `runtime` / `show_end` /
//!   `navigation_completed` / `ready` / `shown` / `state_posted` / `message applied` / `close_requested` /
//!   `window_destroyed` 等，均带 `*_ms` 耗时。**不记录用户目录等隐私路径**。

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use meowody_core::config::{
    BackgroundConfig, BackgroundMaterial, BackgroundStyle, ConversionMode, DiagnosticsConfig, HotkeysConfig,
    LYRIC_BOX_WIDTH_MAX_EPX, LYRIC_BOX_WIDTH_MIN_EPX, LYRIC_CUR_EPX_MAX, LYRIC_CUR_EPX_MIN, LYRICS_SOURCE_KUGOU,
    LYRICS_SOURCE_NETEASE, LYRICS_SOURCE_QQ, LYRICS_SOURCE_SODA, LyricAlignment, LyricColorPreset, LyricMotionDuration,
    LyricSpacingPreset, LyricsBilingualConfig, LyricsConfig, LyricsKaraokeConfig, LyricsLayoutConfig, LyricsLocalMode,
    LyricsMotionConfig, LyricsOnlineRule, LyricsSourcesConfig, LyricsSpacingConfig, LyricsTextConfig, MediaBarConfig,
    MediaSourcesConfig, SPECTRUM_SENSITIVITY_MAX_PERCENT, SPECTRUM_SENSITIVITY_MIN_PERCENT, SettingsBackdrop,
    SourceSelectionMode, SpectrumCaptureSource, SpectrumColorSource, SpectrumConfig, SpectrumStyle, ThemeMode,
};
use meowody_core::{dpi_or_base, px_from_epx};
use webview2_com::Microsoft::Web::WebView2::Win32 as wv2;
use webview2_com::{
    CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, NavigationCompletedEventHandler, ProcessFailedEventHandler,
    WebMessageReceivedEventHandler,
};
use windows::Win32::Foundation::COLORREF;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    CreateSolidBrush, DeleteObject, GetMonitorInfoW, HBRUSH, HGDIOBJ, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromWindow, UpdateWindow,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GCLP_HBRBACKGROUND, GWLP_USERDATA, GetClientRect,
    GetForegroundWindow, GetWindowLongPtrW, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTLEFT, HTRIGHT, HTTOP,
    HTTOPLEFT, HTTOPRIGHT, IDC_ARROW, IsWindow, IsWindowVisible, IsZoomed, KillTimer, LoadCursorW, MINMAXINFO, MSG,
    MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, PostMessageW, PostQuitMessage, QS_ALLINPUT, RegisterClassW,
    SPI_GETWORKAREA, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOWNORMAL, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOZORDER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SendMessageW, SetClassLongPtrW, SetForegroundWindow, SetTimer,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, SystemParametersInfoW, TranslateMessage, WM_CLOSE, WM_DESTROY,
    WM_DPICHANGED, WM_GETMINMAXINFO, WM_NCACTIVATE, WM_NCCALCSIZE, WM_NCLBUTTONDOWN, WM_QUIT, WM_SETFOCUS, WM_SIZE,
    WM_TIMER, WNDCLASSW, WS_EX_APPWINDOW, WS_EX_NOREDIRECTIONBITMAP, WS_OVERLAPPEDWINDOW,
};
use windows::core::{PCSTR, PCWSTR};
use windows061::core::{Interface as _, PCWSTR as PCWSTR61, PWSTR as PWSTR61};

use crate::settings::{SaveState, SettingsAction, SettingsShared};

/// 内嵌页面（`include_str!`，不落盘、不起本地服务）。
const WEB_SETTINGS_HTML: &str = include_str!("../assets/web_settings.html");

/// 窗口类名（`RegisterClassW`；与原生设置窗 `Meowody.Settings` 独立）。
pub const WINDOW_CLASS: &str = "MeowodyWebSettings";
/// 窗口标题（原生标题栏显示）。
pub const WINDOW_TITLE: &str = "Meowody 设置";
/// 设计基准（96 DPI 有效像素，EPX）：与设计稿设置窗口一致的 1280×840。
const DESIGN_W_EPX: i32 = 1280;
const DESIGN_H_EPX: i32 = 840;
/// 最小尺寸（EPX），防止拖到不可用（设计稿侧栏 214 + 主区最小 ~740）。
const MIN_W_EPX: i32 = 960;
/// v2.1 B3：最小高度 640 → 580（1366×768@125% 的逻辑工作区约 614 高，旧 640 会把底部挤出屏幕）。
const MIN_H_EPX: i32 = 580;
/// 页面 ↔ 窗口状态轮询（修订号 / 系统主题 / 保存状态变化）的定时器。
const POLL_TIMER_MS: u32 = 500;
const POLL_TIMER_ID: usize = 1;
/// 消息协议版本（批 3 起为 2：新增 theme/背景/保存状态等）。
const PROTOCOL_VERSION: u32 = 2;

const ENV_FORCE_MISSING: &str = "MEOWODY_WEBVIEW_FORCE_MISSING";
const ENV_DEBUG_PORT: &str = "MEOWODY_WEBVIEW_DEBUG_PORT";

/// v2.4.0 真透明：路线 A 的 `DWMWA_USE_HOSTBACKDROPBRUSH` 需要 Windows 11 22000+；低于该版本走路线 B（Accent）或实色。
const MIN_COMPOSITION_BACKDROP_BUILD: u32 = 22000;
/// 诊断文本状态推送最短间隔（避免 500ms 一次 122KB 推送卡住主线程）。
const DIAGNOSTICS_PUSH_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// 窗口 / 页面底色（与 `assets/web_settings.html` 的 `--bg` 一致）。
/// 窗口在 WebView2 控制器就绪前就已显示，窗口类背景刷用它，保证这段时间显示的是主题底色而不是白底。
const THEME_DARK_RGB: (u8, u8, u8) = (0x1C, 0x1C, 0x20);
const THEME_LIGHT_RGB: (u8, u8, u8) = (0xF7, 0xF7, 0xF9);

/// 恒加的 Chromium 浏览器参数：关闭「原生窗口遮挡计算」。
///
/// 这是对「隐藏/被遮挡的 WebView2 不渲染」的防御性措施（`wry` 等宿主同样使用）。注意：实测
/// 单靠它并不能让「隐藏窗口里创建的 WebView2」恢复导航——根因与修法见 `show()` 步骤 3 的注释。
/// 它与调试端口参数合并后一起传入 `ICoreWebView2EnvironmentOptions::AdditionalBrowserArguments`，
/// 只影响本进程的 WebView2。
const BROWSER_ARG_DISABLE_OCCLUSION: &str = "--disable-features=CalculateNativeWinOcclusion";

/// 环境/控制器创建回调的等待上限（秒）。首启 Runtime 时可能稍慢，给足余量。
const CREATE_WAIT_TIMEOUT: Duration = Duration::from_secs(25);

/// WebView2 设置窗口的具名错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WebSettingsError {
    /// 未检测到 Evergreen Runtime（或命中 `MEOWODY_WEBVIEW_FORCE_MISSING=1` 钩子）。
    #[error("WebView2 Runtime 不可用：{0}")]
    RuntimeUnavailable(String),
    /// 窗口/环境/控制器/导航任一步创建失败；失败路径已清理窗口与控制器，宿主可安全回退。
    #[error("WebView2 设置窗口创建失败：{0}")]
    Create(String),
}

/// WebView2 设置窗口句柄（UI 线程限定；`Drop` 时销毁窗口）。
///
/// 窗口被用户关闭（标题栏 X）后，`is_alive()` 立即变为 `false`；宿主应在下次打开时重新 [`show`]。
static PROCESS_FAILED_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

pub struct WebSettingsWindow {
    hwnd: HWND,
}

impl WebSettingsWindow {
    /// v2.1 U11：WebView2 `ProcessFailed` 是否导致当前窗口关闭（宿主据此回退原生设置窗）。
    pub fn process_failed(&self) -> bool {
        PROCESS_FAILED_HWND.load(std::sync::atomic::Ordering::SeqCst) == self.hwnd.0 as isize
    }

    /// 窗口当前是否可见（`show()` 第 3 步即显示；`ready` 只在仍不可见时兜底补显示）。
    pub fn is_visible(&self) -> bool {
        is_live_hwnd(self.hwnd) && unsafe { IsWindowVisible(self.hwnd).as_bool() }
    }

    /// 原生窗口是否仍存活（`WM_CLOSE` → `DestroyWindow` 之后为 `false`）。
    pub fn is_alive(&self) -> bool {
        is_live_hwnd(self.hwnd)
    }

    /// 把已有窗口带到前台并恢复（最小化时也会恢复），焦点交给内嵌页面。
    pub fn focus(&self) {
        if !self.is_alive() {
            return;
        }
        if !self.is_visible() {
            // 窗口尚不可见（极少数：早显示被 STARTUPINFO 吞掉且页面 ready 前）。宿主可稍后再 focus。
            tracing::info!("web_settings focus_skipped reason=window_not_shown_yet");
            return;
        }
        show_window(self.hwnd);
        let ptr = unsafe { state_ptr(self.hwnd) };
        if let Some(state) = unsafe { ptr.as_mut() } {
            state.move_focus();
        }
        let foreground = unsafe { GetForegroundWindow() == self.hwnd };
        tracing::info!(
            "web_settings focus hwnd=0x{:X} foreground={foreground}",
            self.hwnd.0 as usize
        );
    }

    /// 原生窗口句柄（给宿主/自动化用；窗口销毁后仍返回旧值，先用 `is_alive()` 判断）。
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// 批次 11：请求已打开（或正在加载 ready）的设置窗口跳到指定页。
    ///
    /// 页面尚未发出 `ready` 时先记到 `pending_navigate`，在 `on_page_ready` 下发 state 后补发，
    /// 避免 WebView 仍在导航、JS 监听器未注册时丢消息。返回 `false` 表示页名非法或窗口已失效。
    pub fn navigate_to(&self, page: &str) -> bool {
        if !self.is_alive() || !is_valid_settings_page(page) {
            return false;
        }
        let ptr = unsafe { state_ptr(self.hwnd) };
        if ptr.is_null() {
            return false;
        }
        let Some(state) = (unsafe { ptr.as_mut() }) else {
            return false;
        };
        state.pending_navigate = Some(page.to_string());
        if state.ready_ms.is_some()
            && let Some(webview) = state.webview.clone()
            && let Some(p) = state.pending_navigate.take()
        {
            let ok = post_navigate(&webview, &p);
            tracing::info!(page = %p, ok, "web_settings navigate_to posted");
            return ok;
        }
        tracing::info!(page = %page, "web_settings navigate_to queued until ready");
        true
    }

    /// 主动关闭并销毁窗口（幂等）；随后 `is_alive() == false`。
    pub fn destroy(&mut self) {
        if self.hwnd.0.is_null() {
            return;
        }
        if is_live_hwnd(self.hwnd) {
            tracing::info!("web_settings destroy_requested hwnd=0x{:X}", self.hwnd.0 as usize);
            let _ = unsafe { DestroyWindow(self.hwnd) };
        }
        self.hwnd = HWND(std::ptr::null_mut());
    }
}

impl Drop for WebSettingsWindow {
    fn drop(&mut self) {
        self.destroy();
    }
}

/// 查询本机 Evergreen WebView2 Runtime 版本；未安装或钩子生效时返回 `None`。
///
/// 不要求调用线程已初始化 COM；可在宿主启动自检里安全调用。
pub fn runtime_version() -> Option<String> {
    if force_missing() {
        tracing::info!("web_settings runtime_version_query hook=force_missing -> None");
        return None;
    }
    let mut raw = PWSTR61::null();
    let hr = unsafe { wv2::GetAvailableCoreWebView2BrowserVersionString(PCWSTR61::null(), &mut raw) };
    match hr {
        Ok(()) if !raw.is_null() => {
            // CoTaskMemPWSTR 在 Drop 时 CoTaskMemFree；空串视为不可用。
            let version = webview2_com::CoTaskMemPWSTR::from(raw).to_string();
            let version = version.trim().to_string();
            if version.is_empty() { None } else { Some(version) }
        }
        Ok(()) => None,
        Err(e) => {
            tracing::debug!("web_settings runtime_version_query_failed error={e}");
            None
        }
    }
}

/// 在 UI 线程创建并显示 WebView2 设置窗口（同步返回；窗口创建后立即显示，随后加载页面）。
///
/// 返回 `Ok` 后，宿主只需继续 pump 自己的主消息循环；`Err` 时不会留下半初始化窗口/控制器。
/// 仅可在调用主消息循环的线程（UI 线程）上调用。
///
/// 重试（2026-12-24）：批次 3 起窗口必须先于 WebView2 环境/控制器创建显示（隐藏窗口不提交导航，
/// 见下方步骤 3 的实测记录）；反过来这带来一个小概率竞态——`CreateCoreWebView2Controller`
/// 偶发返回 `HRESULT(0x8007139F)`（ERROR_INVALID_STATE，「组或资源的状态不是执行请求操作的正确状态」，
/// 控制器创建与窗口显示/激活状态变化撞车）。该错误整体重建窗口重试（≤3 次），其余错误不重试。
pub fn show(shared: Arc<SettingsShared>) -> Result<WebSettingsWindow, WebSettingsError> {
    let started = Instant::now();
    const SHOW_MAX_ATTEMPTS: u32 = 3;
    for attempt in 1..=SHOW_MAX_ATTEMPTS {
        match show_attempt(Arc::clone(&shared), started, attempt) {
            Ok(window) => return Ok(window),
            Err(WebSettingsError::Create(message))
                if is_controller_invalid_state(&message) && attempt < SHOW_MAX_ATTEMPTS =>
            {
                tracing::warn!(
                    "web_settings show_retry attempt={attempt} reason=controller_invalid_state detail=控制器创建与窗口显示竞态（ERROR_INVALID_STATE），整体重建重试"
                );
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(err) => return Err(err),
        }
    }
    Err(WebSettingsError::Create(
        "WebView2 设置窗连续 3 次创建失败（控制器创建竞态重试后仍未成功）".to_string(),
    ))
}

/// `CreateCoreWebView2Controller` 与窗口显示撞车的 `ERROR_INVALID_STATE`（0x8007139F）。
///
/// 错误串来自 `create_controller` 的回调/直调两处（`Error { code: HRESULT(0x8007139F), .. }`），
/// 统一按小写匹配，避免 Debug 格式大小写变化漏判。
fn is_controller_invalid_state(message: &str) -> bool {
    message.to_lowercase().contains("0x8007139f")
}

/// `show` 的单次尝试：注册类 → 建窗 → 早显示 → 环境 → 控制器 → 导航 → 等 ready。
fn show_attempt(
    shared: Arc<SettingsShared>,
    started: Instant,
    attempt: u32,
) -> Result<WebSettingsWindow, WebSettingsError> {
    tracing::info!("web_settings show_begin attempt={attempt}");

    // ---- 0) 前置检查：Runtime 可用性（含测试钩子）----
    if force_missing() {
        tracing::warn!("web_settings runtime_unavailable reason=force_missing_hook env={ENV_FORCE_MISSING}");
        return Err(WebSettingsError::RuntimeUnavailable(
            "MEOWODY_WEBVIEW_FORCE_MISSING=1（测试钩子：强制模拟 WebView2 Runtime 缺失）".to_string(),
        ));
    }
    let Some(version) = runtime_version() else {
        tracing::warn!("web_settings runtime_unavailable reason=runtime_not_found");
        return Err(WebSettingsError::RuntimeUnavailable(
            "未检测到 WebView2 Evergreen Runtime（GetAvailableCoreWebView2BrowserVersionString 未返回版本）"
                .to_string(),
        ));
    };
    tracing::info!("web_settings runtime runtime_version={version}");

    let debug_port = debug_port_env();
    let theme_mode = shared.config().theme;
    let theme_dark = effective_theme_dark(theme_mode);

    // ---- 1) COM STA：WebView2 要求 UI 线程为 STA ----
    init_sta()?;

    // ---- 2) 注册窗口类 + 创建隐藏窗口 ----
    let hinstance: HINSTANCE = match unsafe { GetModuleHandleW(None) } {
        Ok(module) => module.into(),
        Err(e) => {
            tracing::error!("web_settings get_module_handle_failed error={e}");
            return Err(WebSettingsError::Create(format!("GetModuleHandleW 失败：{e}")));
        }
    };
    register_class(hinstance, theme_dark);

    let dpi = dpi_or_base(unsafe { GetDpiForSystem() });
    let (x, y, w, h) = centered_outer_rect(DESIGN_W_EPX, DESIGN_H_EPX, dpi);

    let class_w = wide(WINDOW_CLASS);
    let title_w = wide(WINDOW_TITLE);
    let hwnd = unsafe {
        CreateWindowExW(
            // v2.4.0 真透明：无 GDI 重定向表面，DWM 直接合成合成底板 / WebView2（路线 A 的前提之一）。
            WS_EX_APPWINDOW | WS_EX_NOREDIRECTIONBITMAP,
            PCWSTR(class_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(hinstance),
            None,
        )
    };
    let hwnd = match hwnd {
        Ok(hwnd) => hwnd,
        Err(e) => {
            tracing::error!("web_settings create_window_failed error={e}");
            return Err(WebSettingsError::Create(format!("CreateWindowExW 失败：{e}")));
        }
    };
    // v2.4.0 真透明：窗口创建后立刻挂合成底板（早于 WebView2，首帧就是底图）。
    // 路线 A（Windows.UI.Composition）→ 路线 B（Accent）→ 实色，降级都写日志、并在页面明示。
    let backdrop_mode = shared.config().settings_backdrop;
    let backdrop = attach_backdrop(hwnd, backdrop_mode, theme_dark);
    apply_class_background(hwnd, theme_dark, backdrop_solid(backdrop_mode, &backdrop));
    PROCESS_FAILED_HWND.store(0, std::sync::atomic::Ordering::SeqCst);
    tracing::info!(
        "web_settings window_created hwnd=0x{:X} x={x} y={y} w={w} h={h} dpi={dpi} hidden=true",
        hwnd.0 as usize
    );
    // 实测（2026-12-20，Windows 11，WebView2 159）：`CreateWindowExW` 创建隐藏顶层窗时，
    // 系统没有采用 `WM_NCCALCSIZE` 返回 0 的结果，客户区仍是 1264×801（8px 边框 + 31px 标题栏）。
    // 创建后立刻用 `SWP_FRAMECHANGED` 主动触发一次 `WM_NCCALCSIZE`，客户区才等于整窗
    // （1280×840），自绘标题栏成为唯一的标题栏。
    unsafe {
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOACTIVATE);
    }

    // 状态先挂到 GWLP_USERDATA；WM_DESTROY 里 Box::from_raw 回收（见 web_settings_wndproc）。
    let state = Box::new(WindowState::new(
        hwnd,
        Arc::clone(&shared),
        started,
        version.clone(),
        debug_port.clone(),
        theme_dark,
    ));
    let state_ptr = Box::into_raw(state);
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize) };
    // 批次 3：无边框圆角窗 + DWM 深色属性 + 边框色跟随主题。
    apply_window_theme(hwnd, theme_dark);

    // ---- 2.5) v2.4.0 真透明：底板已在上一步挂好；这里只把路线与档位记到窗口状态 ----
    if let Some(state) = unsafe { state_ptr.as_mut() } {
        state.backdrop = backdrop;
        state.seen_backdrop_mode = backdrop_mode;
    }

    // ---- 3) 先显示窗口（必须早于 WebView2 环境 / 控制器的创建）----
    //
    // 实测（WebView2 Runtime 159.0.4402.55，2026-12-20）：宿主窗口在
    // `CreateCoreWebView2EnvironmentWithOptions` / `CreateCoreWebView2Controller` 期间仍是隐藏的，
    // 那么之后无论何时 `ShowWindow`、何时 `NavigateToString`，导航都不会提交——没有
    // `NavigationCompleted`，CDP 页面停在 about:blank（`Page.navigate("about:blank")` 也只收到
    // frameStartedNavigating/frameStartedLoading 然后不再返回，渲染进程随后失联）。
    // 已在环境创建**之前** `ShowWindow` 的对照实验（iso-showearly）里 `navigation_completed
    // success=true` 于 443ms 到达、`ready` 478ms 到达，一切正常。因此这里不再「等 ready 再显示」，
    // 而是在创建 WebView2 之前就把窗口显示出来。
    // 不露白靠两处同色兜底：① 窗口类背景刷 = 主题底色（见 `register_class` / `THEME_*_RGB`）；
    // ② 控制器默认背景色 = 同一底色（见步骤 6）。页面首帧到达前看到的是主题色，而不是白底。
    let show_ms = started.elapsed().as_millis() as u64;
    if let Some(state) = unsafe { state_ptr.as_mut() } {
        state.show_ms = Some(show_ms);
        state.shown = true;
    }
    // 500 ms 轮询：修订号变化 → 下发 state；系统深浅色变化（auto）→ 切换 DWM / 页面主题。
    unsafe { SetTimer(Some(hwnd), POLL_TIMER_ID, POLL_TIMER_MS, None) };
    show_window(hwnd);
    let visible = is_live_hwnd(hwnd) && unsafe { IsWindowVisible(hwnd).as_bool() };
    let foreground = is_live_hwnd(hwnd) && unsafe { GetForegroundWindow() == hwnd };
    tracing::info!(
        "web_settings shown show_ms={show_ms} visible={visible} foreground={foreground} before_environment=true"
    );

    // ---- 4) WebView2 环境（用户数据目录 + 可选远程调试端口）----
    let user_dir = user_data_dir();
    if let Err(e) = std::fs::create_dir_all(&user_dir) {
        tracing::warn!("web_settings user_data_dir_create_failed error={e}");
    }
    let environment = match create_environment(&user_dir, debug_port.as_deref(), started) {
        Ok(env) => env,
        Err(message) => {
            destroy_window(hwnd);
            return Err(WebSettingsError::Create(message));
        }
    };
    if !window_alive_with_state(hwnd, state_ptr) {
        return Err(WebSettingsError::Create("窗口在 WebView2 初始化期间被关闭".to_string()));
    }

    // ---- 5) 控制器 + CoreWebView2 ----
    let controller = match create_controller(&environment, hwnd, started) {
        Ok(controller) => controller,
        Err(message) => {
            destroy_window(hwnd);
            return Err(WebSettingsError::Create(message));
        }
    };
    // H-01：写 `(*state_ptr).controller` 之前必须先确认窗口还活着。
    // `create_controller` 内部会给线程上的所有窗口泵消息（窗口此刻已可见），
    // 用户此时 Alt+F4 → WM_DESTROY 已 `Box::from_raw` 释放 state；先写后查
    // 就是对已释放内存写入（use-after-free）。窗口已不在则就地关闭控制器
    // 并返回 Err，绝不触碰 `state_ptr`。
    if !window_alive_with_state(hwnd, state_ptr) {
        if let Err(e) = unsafe { controller.Close() } {
            tracing::warn!("web_settings controller_close_after_dead_window error={e}");
        }
        return Err(WebSettingsError::Create("窗口在 WebView2 初始化期间被关闭".to_string()));
    }
    // 先挂到 state：此后的任何错误清理都会经 WM_DESTROY→close() 调用 controller.Close()。
    unsafe { (*state_ptr).controller = Some(controller) };
    let webview = match unsafe {
        (*state_ptr)
            .controller
            .as_ref()
            .expect("controller attached above")
            .CoreWebView2()
    } {
        Ok(webview) => webview,
        Err(e) => {
            tracing::error!("web_settings core_webview_failed error={e}");
            destroy_window(hwnd);
            return Err(WebSettingsError::Create(format!(
                "ICoreWebView2Controller::CoreWebView2 失败：{e}"
            )));
        }
    };
    unsafe { (*state_ptr).webview = Some(webview.clone()) };

    // ---- 6) 视图设置 ----
    // 控制器默认背景：不透明档 / Solid 路线用主题实色（页面绘制前也不露白底），其余 A=0 透明，
    // 让合成底板（路线 A）或 Accent 亚克力（路线 B）从页面透明处透出。
    // `SetDefaultBackgroundColor` 定义在 `ICoreWebView2Controller2`（Controller 的扩展接口）上。
    if let Some(state) = unsafe { state_ptr.as_mut() } {
        state.apply_surface_for_mode(backdrop_mode);
    }
    match unsafe { webview.Settings() } {
        Ok(settings) => unsafe {
            let _ = settings.SetAreDefaultContextMenusEnabled(false);
            // 只有显式给了调试端口才允许 DevTools；生产默认关闭。
            let _ = settings.SetAreDevToolsEnabled(debug_port.is_some());
            let _ = settings.SetIsZoomControlEnabled(false);
            let _ = settings.SetIsStatusBarEnabled(false);
            let _ = settings.SetIsWebMessageEnabled(true);
        },
        Err(e) => tracing::warn!("web_settings get_settings_failed error={e}"),
    }
    if let Some(controller) = unsafe { (*state_ptr).controller.as_ref() } {
        let _ = unsafe { controller.SetIsVisible(true) };
    }
    unsafe { (*state_ptr).sync_bounds() };
    // 窗口是在控制器创建之前显示的：那次 WM_SETFOCUS 到来时 `controller` 还是 None（move_focus 为空操作）。
    // 控制器就绪后主动把键盘焦点交给 WebView2，页面里的 Esc 关闭 / Tab / 方向键才收得到键盘输入。
    if let Some(state) = unsafe { state_ptr.as_mut() }
        && state.shown
    {
        state.move_focus();
    }

    // ---- 7) 事件回调（必须在 NavigateToString 之前注册）----
    let meta = Meta {
        hwnd: hwnd.0 as isize,
        created: started,
        runtime_version: version.clone(),
        debug_port: debug_port.clone(),
        theme_dark,
    };

    let shared_message = Arc::clone(&shared);
    let meta_message = meta.clone();
    let message_handler = WebMessageReceivedEventHandler::create(Box::new(move |sender, args| {
        if let (Some(sender), Some(args)) = (sender.as_ref(), args.as_ref()) {
            on_web_message(sender, args, &shared_message, &meta_message);
        }
        Ok(())
    }));
    let mut message_token: i64 = 0;
    if let Err(e) = unsafe { webview.add_WebMessageReceived(&message_handler, &mut message_token) } {
        tracing::error!("web_settings add_web_message_handler_failed error={e}");
        destroy_window(hwnd);
        return Err(WebSettingsError::Create(format!("注册 WebMessageReceived 失败：{e}")));
    }
    unsafe { (*state_ptr).message_token = Some(message_token) };

    let shared_navigation = Arc::clone(&shared);
    let meta_navigation = meta.clone();
    let navigation_handler = NavigationCompletedEventHandler::create(Box::new(move |sender, args| {
        on_navigation_completed(sender.as_ref(), args.as_ref(), &shared_navigation, &meta_navigation);
        Ok(())
    }));
    let mut navigation_token: i64 = 0;
    if let Err(e) = unsafe { webview.add_NavigationCompleted(&navigation_handler, &mut navigation_token) } {
        tracing::error!("web_settings add_navigation_handler_failed error={e}");
        destroy_window(hwnd);
        return Err(WebSettingsError::Create(format!("注册 NavigationCompleted 失败：{e}")));
    }
    unsafe { (*state_ptr).navigation_token = Some(navigation_token) };

    // v2.1 U11：WebView2 渲染/浏览器进程异常退出 → 关闭 WebView 壳，宿主回退原生设置窗。
    let failed_hwnd = hwnd.0 as isize;
    let failed_handler = ProcessFailedEventHandler::create(Box::new(move |_sender, args| {
        let mut kind_out = wv2::COREWEBVIEW2_PROCESS_FAILED_KIND(0);
        let kind = args
            .as_ref()
            .and_then(|a| unsafe { a.ProcessFailedKind(&mut kind_out).ok().map(|_| kind_out.0 as u32) })
            .unwrap_or(u32::MAX);
        on_process_failed(failed_hwnd, kind);
        Ok(())
    }));
    let mut process_failed_token: i64 = 0;
    match unsafe { webview.add_ProcessFailed(&failed_handler, &mut process_failed_token) } {
        Ok(()) => unsafe { (*state_ptr).process_failed_token = Some(process_failed_token) },
        Err(e) => tracing::warn!("web_settings add_process_failed_handler_failed error={e}"),
    }
    // 测试钩子：模拟一次 ProcessFailed（须在窗口显示后、已注册处理器后触发）。
    if std::env::var("MEOWODY_WEBVIEW_SIMULATE_PROCESS_FAILED").is_ok_and(|v| v == "1") {
        on_process_failed(hwnd.0 as isize, 1);
    }

    // ---- 8) 注入内嵌 HTML（NavigateToString；无本地服务器、无文件路径）----
    // 窗口已在步骤 3 显示（必须早于环境/控制器的创建，见那里的注释）。
    if !window_alive_with_state(hwnd, state_ptr) {
        return Err(WebSettingsError::Create("窗口在 WebView2 初始化期间被关闭".to_string()));
    }

    // 诊断开关（默认不设置）：用一段最小 HTML 替换内嵌页面，用来区分「页面自身问题」与
    // 「WebView2 运行时 / 宿主环境问题」。仅在排障时使用。
    let test_html = std::env::var("MEOWODY_WEBVIEW_TEST_HTML").ok();
    let html: &str = test_html.as_deref().unwrap_or(WEB_SETTINGS_HTML);
    let html_w = wide(html);
    if let Err(e) = unsafe { webview.NavigateToString(PCWSTR61(html_w.as_ptr())) } {
        tracing::error!("web_settings navigate_failed error={e}");
        destroy_window(hwnd);
        return Err(WebSettingsError::Create(format!("NavigateToString 失败：{e}")));
    }

    let visible = is_live_hwnd(hwnd) && unsafe { IsWindowVisible(hwnd).as_bool() };
    let foreground = is_live_hwnd(hwnd) && unsafe { GetForegroundWindow() == hwnd };
    tracing::info!(
        "web_settings show_end show_ms={show_ms} visible={visible} foreground={foreground} shown_before_environment=true debug_port={} theme={}",
        debug_port.as_deref().unwrap_or("none"),
        if theme_dark { "dark" } else { "light" }
    );

    Ok(WebSettingsWindow { hwnd })
}

// ============================================================================
// 状态与回调
// ============================================================================

/// 回调可用的只读上下文（`hwnd` 以 `isize` 保存，避免闭包捕获 `!Send` 句柄）。
#[derive(Clone)]
struct Meta {
    hwnd: isize,
    created: Instant,
    runtime_version: String,
    debug_port: Option<String>,
    theme_dark: bool,
}

impl Meta {
    fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut c_void)
    }
}

/// v2.1 U11：记录 WebView2 ProcessFailed 并把窗口排入关闭（宿主下一拍回退原生设置窗）。
fn on_process_failed(hwnd_val: isize, kind: u32) {
    // P2-25：与 `COREWEBVIEW2_PROCESS_FAILED_KIND` 对齐：
    // 0=BROWSER_PROCESS_EXITED、1=RENDER_PROCESS_EXITED、
    // 2=RENDER_PROCESS_UNRESPONSIVE、3=FRAME_RENDER_PROCESS_EXITED。
    // 原先 2/3 写反且臆造了 `failed_launch`，诊断日志会误导排障。
    let kind_name = match kind {
        0 => "browser_process_exited",
        1 => "render_process_exited",
        2 => "render_process_unresponsive",
        3 => "frame_render_process_exited",
        _ => "unknown",
    };
    tracing::warn!("web_settings process_failed kind={kind_name} hwnd=0x{hwnd_val:X}");
    PROCESS_FAILED_HWND.store(hwnd_val, std::sync::atomic::Ordering::SeqCst);
    let hwnd = HWND(hwnd_val as *mut c_void);
    if is_live_hwnd(hwnd) {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

// ============================================================================
// v2.4.0 真透明：合成底图状态 / 辅助
// ============================================================================

/// v2.4.0 真透明：设置窗底图当前走哪条路线（Step 0 探针结论，见 `composition` 模块文档）。
enum Backdrop {
    /// 路线 A：Windows.UI.Composition 合成底板。
    /// 玻璃 = 全透明画刷（零模糊直透桌面）、磨砂 = 宿主背景刷（系统模糊）、不透明 = 主题实色画刷。
    Composition(crate::composition::CompositionBackdrop),
    /// 路线 B（保底）：`SetWindowCompositionAttribute` Accent（磨砂 = 亚克力，玻璃 = 透明渐变）。
    Accent,
    /// 全部失败：页面 + 窗口类背景刷给主题实色（页面顶部明示）。
    Solid,
}

impl Backdrop {
    /// 路线是否能让窗口透出底图（Accent / Composition）；Solid 只能实色。
    fn is_translucent(&self) -> bool {
        !matches!(self, Backdrop::Solid)
    }
}

/// 当前设置窗实际生效的底图路线（`state` JSON 的 `backdrop_route` 字段用；`build_state_json` 是
/// 无窗口状态的自由函数，故用进程级静态记录——同一进程只有一个设置窗）。
static BACKDROP_ROUTE: AtomicU8 = AtomicU8::new(2);

fn set_backdrop_route_static(route: &str) {
    let value = match route {
        "composition" => 0u8,
        "accent" => 1,
        _ => 2,
    };
    BACKDROP_ROUTE.store(value, Ordering::Relaxed);
}

fn backdrop_route_static() -> &'static str {
    match BACKDROP_ROUTE.load(Ordering::Relaxed) {
        0 => "composition",
        1 => "accent",
        _ => "solid",
    }
}

/// 读取当前 OS build 号（`ntdll!RtlGetVersion`，不受 manifest 版本声明影响）。
pub(crate) fn os_build_number() -> Option<u32> {
    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // SAFETY: ntdll 常驻；RtlGetVersion 写满 OSVERSIONINFOW；签名固定。
    unsafe {
        let ntdll = GetModuleHandleW(windows::core::w!("ntdll.dll")).ok()?;
        let proc = GetProcAddress(ntdll, PCSTR(c"RtlGetVersion".as_ptr().cast()))?;
        let f: unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32 = std::mem::transmute(proc);
        if f(&mut info) == 0 {
            Some(info.dwBuildNumber)
        } else {
            None
        }
    }
}
/// 挂在 `GWLP_USERDATA` 上的窗口状态（Box 所有权在 `show()`，WM_DESTROY 时回收）。
struct WindowState {
    hwnd: HWND,
    shared: Arc<SettingsShared>,
    /// 窗口创建时刻（拼 `Meta` 用）。
    created: Instant,
    /// WebView2 Runtime 版本（拼 `Meta` → 页面 `meta.runtime_version` 用）。
    runtime_version: String,
    /// 调试端口（仅诊断环境变量启用时 Some；拼 `Meta` → 页面 `meta.debug_port` 用）。
    debug_port: Option<String>,
    /// 当前窗口的深色/浅色（`theme=auto` 时也会随系统深浅色变化）。
    theme_dark: bool,
    controller: Option<wv2::ICoreWebView2Controller>,
    webview: Option<wv2::ICoreWebView2>,
    message_token: Option<i64>,
    navigation_token: Option<i64>,
    process_failed_token: Option<i64>,
    show_ms: Option<u64>,
    navigation_ms: Option<u64>,
    ready_ms: Option<u64>,
    /// 上次向页面下发 state 时看到的 `SettingsShared::revision()`。
    seen_revision: u64,
    /// 是否已经执行过 ShowWindow（避免重复 ready 再次抢焦点）。
    shown: bool,
    /// 上次下发 state 时窗口是否最大化（用于标题栏 ♢/□ 图标同步）。
    maximized: bool,
    /// 上次下发 state 时的保存状态指纹（`state|message`）：保存状态变化不改 revision，
    /// 需要单独比较，页面才能收到「正在保存 / 已保存 / 保存失败」。
    seen_save: String,
    /// 上次下发 state 时看到的诊断摘要文本（会话每 1 s 刷新一次，不递增 config revision）。
    seen_diagnostics: String,
    reset_undo: Option<ResetUndo>,
    reset_undo_seq: u64,
    reset_feedback_seq: u64,
    reset_notice: Option<String>,
    /// 批次 11：宿主请求页面跳转到的设置页（等待页面 `ready` 后下发，避免监听器未注册丢消息）。
    pending_navigate: Option<String>,
    /// v2.4.0 真透明：当前底图路线（Composition / Accent / Solid）。
    backdrop: Backdrop,
    /// 上次切档时看到的档位（用于即时切换玻璃 / 磨砂 / 不透明）。
    seen_backdrop_mode: SettingsBackdrop,
    /// 页面当前可见的设置页（`page_visible` 消息回报；默认外观页）。
    visible_page: String,
    /// 上次向页面下发 state 的时刻（诊断文本推送节流用）。
    last_state_post: Option<Instant>,
}

/// 批次 11：允许宿主 `navigate_to` 跳转的 8 个页面 id。
const SETTINGS_PAGES: [&str; 8] = [
    "appearance",
    "layout",
    "spectrum",
    "lyrics",
    "background",
    "hotkeys",
    "media_sources",
    "diagnostics",
];

fn is_valid_settings_page(page: &str) -> bool {
    SETTINGS_PAGES.contains(&page)
}

struct ResetUndo {
    token: u64,
    label: String,
    before: meowody_core::Config,
    after: meowody_core::Config,
}

fn undo_state_json(undo: Option<&ResetUndo>, notice: Option<&str>, seq: u64) -> serde_json::Value {
    serde_json::json!({
        "available": undo.is_some(),
        "token": undo.map(|u| u.token).unwrap_or(0),
        "label": undo.map(|u| u.label.as_str()).unwrap_or(""),
        "notice": notice.unwrap_or(""),
        "seq": seq,
    })
}

impl WindowState {
    fn new(
        hwnd: HWND,
        shared: Arc<SettingsShared>,
        created: Instant,
        runtime_version: String,
        debug_port: Option<String>,
        theme_dark: bool,
    ) -> Self {
        let seen_revision = shared.revision();
        let seen_save = save_fingerprint(&shared.save_state());
        let seen_diagnostics = shared.diagnostics();
        Self {
            hwnd,
            shared,
            created,
            runtime_version,
            debug_port,
            theme_dark,
            controller: None,
            webview: None,
            message_token: None,
            navigation_token: None,
            process_failed_token: None,
            show_ms: None,
            navigation_ms: None,
            ready_ms: None,
            seen_revision,
            shown: false,
            maximized: false,
            seen_save,
            seen_diagnostics,
            reset_undo: None,
            reset_undo_seq: 0,
            reset_feedback_seq: 0,
            reset_notice: None,
            pending_navigate: None,
            backdrop: Backdrop::Solid,
            seen_backdrop_mode: SettingsBackdrop::default(),
            visible_page: "appearance".to_string(),
            last_state_post: None,
        }
    }

    /// v2.4.0 真透明：跟随配置即时切换「玻璃 / 磨砂 / 不透明」三档。
    ///
    /// 只换底图画刷（路线 A）或 Accent 状态（路线 B）；不重建窗口、不重建 WebView2、不抓屏。
    fn sync_backdrop(&mut self) {
        let want = self.shared.config().settings_backdrop;
        if want == self.seen_backdrop_mode {
            return;
        }
        self.seen_backdrop_mode = want;
        match &mut self.backdrop {
            Backdrop::Composition(layer) => {
                let ok = layer.set_mode(want, self.theme_dark);
                tracing::info!(
                    "web_settings backdrop_switched mode={} route=composition brush_ok={ok}",
                    want.as_str()
                );
            }
            Backdrop::Accent => {
                let ok = crate::composition::apply_accent(self.hwnd, want, self.theme_dark);
                tracing::info!(
                    "web_settings backdrop_switched mode={} route=accent ok={ok}",
                    want.as_str()
                );
            }
            Backdrop::Solid => {
                tracing::info!("web_settings backdrop_switched mode={} route=solid", want.as_str());
            }
        }
        self.apply_surface_for_mode(want);
    }

    /// 窗口类背景刷 + WebView2 控制器默认背景：不透明档（或 Solid 路线）用主题实色，其余透明。
    fn apply_surface_for_mode(&self, mode: SettingsBackdrop) {
        let solid = mode == SettingsBackdrop::Opaque || !self.backdrop.is_translucent();
        apply_class_background(self.hwnd, self.theme_dark, solid);
        apply_controller_background(self.controller.as_ref(), self.theme_dark, solid);
    }

    /// `WM_SIZE` / `WM_DPICHANGED`：合成底板尺寸跟随客户区（路线 A）。
    fn resize_backdrop(&mut self) {
        if let Backdrop::Composition(layer) = &mut self.backdrop {
            layer.resize(self.hwnd);
        }
    }

    /// 批次 3：500 ms 轮询——修订号或系统深浅色变化时刷新窗口主题并通知页面。
    fn poll_changes(&mut self) {
        let Some(webview) = self.webview.clone() else {
            return;
        };
        let theme_mode = self.shared.config().theme;
        let want_dark = effective_theme_dark(theme_mode);
        let mut theme_changed = false;
        if want_dark != self.theme_dark {
            self.theme_dark = want_dark;
            apply_window_theme(self.hwnd, want_dark);
            // 不透明档的合成画刷 / 类背景刷 / 控制器背景色都要跟主题换色；玻璃、磨砂不受主题影响。
            if self.seen_backdrop_mode == SettingsBackdrop::Opaque
                && let Backdrop::Composition(layer) = &mut self.backdrop
            {
                let _ = layer.set_mode(SettingsBackdrop::Opaque, want_dark);
            }
            self.apply_surface_for_mode(self.seen_backdrop_mode);
            theme_changed = true;
            tracing::info!(
                "web_settings theme_changed theme={} theme_mode={}",
                if want_dark { "dark" } else { "light" },
                theme_mode.as_str()
            );
        }
        let revision = self.shared.revision();
        let revision_changed = revision != self.seen_revision;
        let now_maximized = unsafe { IsZoomed(self.hwnd).as_bool() };
        let max_changed = now_maximized != self.maximized;
        self.maximized = now_maximized;
        let save_fp = save_fingerprint(&self.shared.save_state());
        let save_changed = save_fp != self.seen_save;
        let diagnostics_now = self.shared.diagnostics();
        let diagnostics_changed = diagnostics_now != self.seen_diagnostics;
        // 诊断文本推送瘦身（必做）：仅诊断页可见 + 文本变化 + 距上次 state 推送 ≥1s 才推；
        // 其它 state 推送（主题 / 修订 / 保存）不受影响，配置语义不变。
        let diagnostics_visible = self.visible_page == "diagnostics";
        let diagnostics_due = diagnostics_changed
            && diagnostics_visible
            && self
                .last_state_post
                .is_none_or(|t| t.elapsed() >= DIAGNOSTICS_PUSH_MIN_INTERVAL);
        if theme_changed || max_changed || revision_changed || save_changed || diagnostics_due {
            self.seen_revision = revision;
            self.seen_save = save_fp;
            self.seen_diagnostics = diagnostics_now;
            self.last_state_post = Some(Instant::now());
            let meta = Meta {
                hwnd: self.hwnd.0 as isize,
                created: self.created,
                runtime_version: self.runtime_version.clone(),
                debug_port: self.debug_port.clone(),
                theme_dark: self.theme_dark,
            };
            let reason = if theme_changed {
                "theme"
            } else if revision_changed {
                "revision"
            } else if save_changed {
                "save"
            } else if diagnostics_due {
                "diagnostics"
            } else {
                "maximized"
            };
            post_state(&webview, &self.shared, &meta, reason);
        }
        // v2.4.0 真透明：配置里切换玻璃 / 磨砂 / 不透明时即时换底图画刷（不抓屏、不重建窗口）。
        self.sync_backdrop();
    }

    /// 让控制器铺满当前客户区（WM_SIZE / 首建 / DPI 变更后调用）。
    fn sync_bounds(&mut self) {
        let Some(controller) = self.controller.as_ref() else {
            return;
        };
        let mut client = RECT::default();
        if unsafe { GetClientRect(self.hwnd, &mut client) }.is_err() {
            return;
        }
        let bounds = windows061::Win32::Foundation::RECT {
            left: 0,
            top: 0,
            right: client.right.max(0),
            bottom: client.bottom.max(0),
        };
        if let Err(e) = unsafe { controller.SetBounds(bounds) } {
            tracing::warn!(
                "web_settings set_bounds_failed right={} bottom={} error={e}",
                bounds.right,
                bounds.bottom
            );
        }
    }

    /// 把键盘焦点交给 WebView2（页面本身）。只在窗口已显示后调用（见 `WM_SETFOCUS` /
    /// `show()` 第 6 步），避免隐藏窗口抢焦点。
    fn move_focus(&mut self) {
        if let Some(controller) = self.controller.as_ref() {
            let _ = unsafe { controller.MoveFocus(wv2::COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC) };
        }
    }

    /// `WM_DESTROY` 清理：摘事件 → `controller.Close()` → 释放 COM 引用。幂等。
    fn close(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), POLL_TIMER_ID);
        }
        if let Some(controller) = self.controller.take() {
            if let Some(webview) = self.webview.take() {
                if let Some(token) = self.message_token.take()
                    && let Err(e) = unsafe { webview.remove_WebMessageReceived(token) }
                {
                    tracing::debug!("web_settings remove_message_handler_failed error={e}");
                }
                if let Some(token) = self.navigation_token.take()
                    && let Err(e) = unsafe { webview.remove_NavigationCompleted(token) }
                {
                    tracing::debug!("web_settings remove_navigation_handler_failed error={e}");
                }
                if let Some(token) = self.process_failed_token.take()
                    && let Err(e) = unsafe { webview.remove_ProcessFailed(token) }
                {
                    tracing::debug!("web_settings remove_process_failed_handler_failed error={e}");
                }
            }
            if let Err(e) = unsafe { controller.Close() } {
                tracing::warn!("web_settings controller_close_failed error={e}");
            }
            tracing::info!("web_settings controller_closed");
        }
        let config = self.shared.config();
        tracing::info!("web_settings state_dropped avoid_icons={}", config.avoid_icons);
    }
}

/// WebView2 设置窗口的消息过程。仅处理窗口生命周期/尺寸/焦点；其余交 `DefWindowProcW`。
unsafe extern "system" fn web_settings_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        // ---- 批次 3：无边框圆角窗 ----
        WM_NCCALCSIZE => {
            if wparam.0 == 0 {
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            }
            // 客户区 = 整个窗口（没有系统标题栏与边框）；最大化由 WM_GETMINMAXINFO 约束在
            // 显示器工作区内，不会出现粗边框窗口最大化时向外扩 8px 的问题。
            LRESULT(0)
        }
        WM_NCACTIVATE => LRESULT(1),
        WM_TIMER => {
            if wparam.0 == POLL_TIMER_ID {
                let ptr = unsafe { state_ptr(hwnd) };
                if let Some(state) = unsafe { ptr.as_mut() } {
                    state.poll_changes();
                }
            }
            LRESULT(0)
        }
        WM_SIZE => {
            let ptr = unsafe { state_ptr(hwnd) };
            if let Some(state) = unsafe { ptr.as_mut() } {
                state.sync_bounds();
                state.resize_backdrop();
            }
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let mmi = lparam.0 as *mut MINMAXINFO;
            if mmi.is_null() {
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            }
            let dpi = dpi_or_base(unsafe { GetDpiForWindow(hwnd) });
            let mut min_h = scaled(MIN_H_EPX, dpi);
            // 最大化时正好铺满当前显示器的工作区（无边框窗不保留系统的外扩边框）。
            unsafe {
                let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                let mut info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(monitor, &mut info).as_bool() {
                    let work = info.rcWork;
                    let mon = info.rcMonitor;
                    let work_h = work.bottom - work.top;
                    // v2.1 §5.1：窗口高度不超过工作区高 − 32px（最小高度也随工作区收口）。
                    min_h = min_h.min((work_h - 32).max(1));
                    (*mmi).ptMaxPosition.x = work.left - mon.left;
                    (*mmi).ptMaxPosition.y = work.top - mon.top;
                    (*mmi).ptMaxSize.x = work.right - work.left;
                    (*mmi).ptMaxSize.y = work_h;
                }
                (*mmi).ptMinTrackSize.x = scaled(MIN_W_EPX, dpi);
                (*mmi).ptMinTrackSize.y = min_h;
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            // 按系统建议矩形跟随 DPI 变化（跨显示器拖动时）。
            let suggested = lparam.0 as *const RECT;
            if !suggested.is_null() {
                let r = unsafe { *suggested };
                let _ = unsafe {
                    SetWindowPos(
                        hwnd,
                        None,
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    )
                };
            }
            let ptr = unsafe { state_ptr(hwnd) };
            if let Some(state) = unsafe { ptr.as_mut() } {
                state.sync_bounds();
                state.resize_backdrop();
            }
            LRESULT(0)
        }
        WM_SETFOCUS => {
            let ptr = unsafe { state_ptr(hwnd) };
            if let Some(state) = unsafe { ptr.as_mut() }
                && state.shown
            {
                state.move_focus();
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            tracing::info!("web_settings close_requested source=wm_close");
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            let ptr = unsafe { state_ptr(hwnd) };
            if !ptr.is_null() {
                // 先摘掉指针，防止 close() 内的 COM 调用重入 wndproc 时二次释放。
                unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
                let mut state = unsafe { Box::from_raw(ptr) };
                state.close();
                drop(state);
            }
            tracing::info!("web_settings window_destroyed hwnd=0x{:X}", hwnd.0 as usize);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// 页面 `{type:"ready"}`：记录 `ready_ms` → 下发 state → 兜底确保窗口可见（正常已在 `show()` 第 3 步
/// 显示过；这里只在窗口仍不可见时补一次 ShowWindow + 前台 + 焦点）。
///
/// 注意：`show_window` 会同步触发 WM_SETFOCUS/WM_SIZE 重入 wndproc，因此这里不长期持有
/// `&mut WindowState`，每次操作前用 `state_ptr()` 现取。
fn on_page_ready(sender: &wv2::ICoreWebView2, value: &serde_json::Value, shared: &Arc<SettingsShared>, meta: &Meta) {
    let page_ms = value
        .get("page_ms")
        .and_then(|v| v.as_f64())
        .map(|v| v.round() as u64)
        .unwrap_or(0);
    let hwnd = meta.hwnd();
    let ptr = unsafe { state_ptr(hwnd) };
    if ptr.is_null() {
        return;
    }

    let mut first_ready_ms: Option<u64> = None;
    let mut show_now = false;
    let mut show_ms: Option<u64> = None;
    let mut nav_ms: Option<u64> = None;
    // 兜底判定看窗口「实际是否可见」，而不是只看 `state.shown`：首开时 ShowWindow 若受
    // STARTUPINFO.wShowWindow（如 SW_HIDE）影响没生效，页面 ready 时再补一次。
    let visible_now = is_live_hwnd(hwnd) && unsafe { IsWindowVisible(hwnd).as_bool() };
    if let Some(state) = unsafe { ptr.as_mut() } {
        if state.ready_ms.is_none() {
            let ready_ms = meta.created.elapsed().as_millis() as u64;
            state.ready_ms = Some(ready_ms);
            first_ready_ms = Some(ready_ms);
            show_ms = state.show_ms;
            nav_ms = state.navigation_ms;
        }
        if !visible_now {
            state.shown = true;
            show_now = true;
        }
    }

    if let Some(ready_ms) = first_ready_ms {
        tracing::info!(
            "web_settings ready ready_ms={ready_ms} page_ms={page_ms} nav_ms={} show_ms={}",
            nav_ms.map(|v| v.to_string()).unwrap_or_else(|| "none".to_string()),
            show_ms.map(|v| v.to_string()).unwrap_or_else(|| "none".to_string()),
        );
    }

    // 先下发真实配置（页面据此渲染），再（必要时）补显示窗口。
    post_state(sender, shared, meta, "ready");
    unsafe {
        let ptr = state_ptr(hwnd);
        if let Some(state) = ptr.as_mut() {
            state.seen_diagnostics = shared.diagnostics();
            state.last_state_post = Some(Instant::now());
        }
    }
    unsafe {
        let ptr = state_ptr(hwnd);
        if let Some(state) = ptr.as_mut()
            && let Some(page) = state.pending_navigate.take()
        {
            post_navigate(sender, &page);
        }
    }

    if show_now {
        show_window(hwnd);
        let ptr = unsafe { state_ptr(hwnd) };
        if let Some(state) = unsafe { ptr.as_mut() } {
            state.move_focus();
        }
        let visible = is_live_hwnd(hwnd) && unsafe { IsWindowVisible(hwnd).as_bool() };
        let foreground = is_live_hwnd(hwnd) && unsafe { GetForegroundWindow() == hwnd };
        tracing::info!(
            "web_settings shown ready_ms={} show_ms={} visible={visible} foreground={foreground}",
            first_ready_ms.unwrap_or(0),
            show_ms.map(|v| v.to_string()).unwrap_or_else(|| "none".to_string()),
        );
    }

    // v2.4.0 真透明：底板由系统合成器每帧提供，无需页面 ready 后补发任何底图。
}

/// 页面 `{type:"set",key,value}` 或 `{type:"close"}` 等控制消息。
fn on_web_message(
    sender: &wv2::ICoreWebView2,
    args: &wv2::ICoreWebView2WebMessageReceivedEventArgs,
    shared: &Arc<SettingsShared>,
    meta: &Meta,
) {
    let mut raw = PWSTR61::null();
    if let Err(e) = unsafe { args.WebMessageAsJson(&mut raw) } {
        tracing::warn!("web_settings message_read_failed error={e}");
        return;
    }
    // take_pwstr 负责 CoTaskMemFree。
    let text = webview2_com::take_pwstr(raw);
    let value: serde_json::Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(e) => {
            tracing::warn!("web_settings message_parse_failed error={e}");
            return;
        }
    };
    let kind = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match kind {
        "ready" => on_page_ready(sender, &value, shared, meta),
        "set" => on_page_set(sender, &value, shared, meta),
        "page_visible" => {
            let page = value.get("page").and_then(|v| v.as_str()).unwrap_or("");
            let ptr = unsafe { state_ptr(meta.hwnd()) };
            let mut request_diag = false;
            if let Some(state) = unsafe { ptr.as_mut() }
                && state.visible_page != page
            {
                state.visible_page = page.to_string();
                request_diag = page == "diagnostics";
            }
            tracing::debug!("web_settings page_visible page={page}");
            if request_diag {
                post_state(sender, shared, meta, "diagnostics");
                let ptr = unsafe { state_ptr(meta.hwnd()) };
                if let Some(state) = unsafe { ptr.as_mut() } {
                    state.seen_diagnostics = shared.diagnostics();
                    state.last_state_post = Some(Instant::now());
                }
            }
        }
        "window" => on_window_action(&value, meta),
        "retry_save" => {
            shared.request_retry_save();
            shared.set_save_state(SaveState::Saving);
            tracing::info!("web_settings save_retry_requested");
            post_state(sender, shared, meta, "retry_save");
        }
        "reset_page" => on_page_reset(sender, &value, shared, meta),
        "hotkeys_retry" => {
            shared.push_action(SettingsAction::RetryHotkeys);
            tracing::info!("web_settings hotkeys_retry requested");
            post_state(sender, shared, meta, "hotkeys_retry");
        }
        "reset_all" => on_reset_all(sender, shared, meta),
        "undo_reset" => on_undo_reset(sender, &value, shared, meta),
        "dismiss_reset_undo" => on_dismiss_reset_undo(sender, &value, shared, meta),
        "diagnostic_action" => match parse_diagnostic_action(&value) {
            Ok(action) => {
                shared.push_action(action);
                tracing::info!(?action, "web_settings diagnostic_action_queued");
                post_state(sender, shared, meta, "action");
            }
            Err(reason) => {
                tracing::warn!(reason, "web_settings diagnostic_action rejected");
                post_state(sender, shared, meta, "reject");
            }
        },
        "close" => {
            tracing::info!("web_settings close_requested source=page_escape");
            let hwnd = meta.hwnd();
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        other => {
            tracing::warn!("web_settings message_ignored type={other:?}");
            post_state(sender, shared, meta, "unknown_message");
        }
    }
}

/// 自绘标题栏的窗口控制：`{"type":"window","action":...}`。
///
/// 拖动 / 边缘缩放用 `ReleaseCapture` + `SendMessageW(WM_NCLBUTTONDOWN, HTCAPTION|HT…)` 交给
/// 系统原生的移动/缩放循环（WebView2 子窗口铺满客户区，父窗口收不到 `WM_NCHITTEST`）。
fn on_window_action(value: &serde_json::Value, meta: &Meta) {
    let hwnd = meta.hwnd();
    if !is_live_hwnd(hwnd) {
        return;
    }
    let action = value.get("action").and_then(|v| v.as_str()).unwrap_or("");
    match action {
        "minimize" => {
            tracing::info!("web_settings window_action action=minimize");
            let _ = unsafe { ShowWindow(hwnd, SW_MINIMIZE) };
        }
        "maximize" => {
            tracing::info!("web_settings window_action action=maximize");
            let _ = unsafe { ShowWindow(hwnd, SW_MAXIMIZE) };
        }
        "restore" => {
            tracing::info!("web_settings window_action action=restore");
            let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
        }
        "toggle_maximize" => {
            let zoomed = unsafe { IsZoomed(hwnd).as_bool() };
            tracing::info!("web_settings window_action action=toggle_maximize zoomed={zoomed}");
            let _ = unsafe { ShowWindow(hwnd, if zoomed { SW_RESTORE } else { SW_MAXIMIZE }) };
        }
        "close" => {
            tracing::info!("web_settings window_action action=close");
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        "drag" => {
            // SAFETY: hwnd 是活着的本窗口；WM_NCLBUTTONDOWN(HTCAPTION) 进入系统移动循环。
            unsafe {
                let _ = ReleaseCapture();
                SendMessageW(
                    hwnd,
                    WM_NCLBUTTONDOWN,
                    Some(WPARAM(HTCAPTION as usize)),
                    Some(LPARAM(0)),
                );
            }
        }
        "resize" => {
            let edge = value.get("edge").and_then(|v| v.as_str()).unwrap_or("");
            let hit = match edge {
                "left" => HTLEFT,
                "right" => HTRIGHT,
                "top" => HTTOP,
                "bottom" => HTBOTTOM,
                "top-left" => HTTOPLEFT,
                "top-right" => HTTOPRIGHT,
                "bottom-left" => HTBOTTOMLEFT,
                "bottom-right" => HTBOTTOMRIGHT,
                other => {
                    tracing::warn!("web_settings window_action resize_ignored edge={other:?}");
                    return;
                }
            };
            tracing::info!("web_settings window_action action=resize edge={edge}");
            unsafe {
                let _ = ReleaseCapture();
                SendMessageW(hwnd, WM_NCLBUTTONDOWN, Some(WPARAM(hit as usize)), Some(LPARAM(0)));
            }
        }
        other => tracing::warn!("web_settings window_action ignored action={other:?}"),
    }
}

fn page_reset_label(page: &str) -> Option<&'static str> {
    match page {
        "appearance" => Some("外观"),
        "layout" => Some("布局"),
        "spectrum" => Some("频谱"),
        "lyrics" => Some("歌词"),
        "background" => Some("背景"),
        "hotkeys" => Some("快捷键"),
        "media_sources" => Some("播放来源"),
        "diagnostics" => Some("诊断"),
        _ => None,
    }
}

/// 页级恢复默认纯函数（保持批次 5–9 既有字段归属契约）：未知页返回 `None` 且不改配置。
fn apply_page_reset(config: &mut meowody_core::Config, page: &str) -> Option<bool> {
    page_reset_label(page)?;
    let before = config.clone();
    match page {
        "appearance" => {
            config.theme = ThemeMode::Auto;
            config.lyrics.hover_time = false;
            config.background.material = BackgroundMaterial::Transparent;
            config.background.keep_when_idle = false;
            config.avoid_icons = true;
            config.media_bar = MediaBarConfig::default();
            config.settings_backdrop = SettingsBackdrop::default();
        }
        "spectrum" => config.spectrum = SpectrumConfig::default(),
        "lyrics" => {
            reset_lyrics_page(config);
        }
        "layout" => {
            reset_layout_page(config);
        }
        "background" => {
            reset_background_page(config);
        }
        "hotkeys" => {
            reset_hotkeys_page(config);
        }
        "media_sources" => {
            reset_media_sources_page(config);
        }
        "diagnostics" => {
            reset_diagnostics_page(config);
        }
        _ => return None,
    }
    Some(*config != before)
}

/// 全量恢复默认（批次 10 U-04 用户裁决）：所有可见设置回默认；
/// 内部 `visible` / `target_device` / `coexist_hint_shown` 与 `version` 保持不动。
fn apply_reset_all(config: &mut meowody_core::Config) -> bool {
    let before = config.clone();
    let version = config.version;
    let visible = config.visible;
    let target_device = config.target_device.clone();
    let coexist_hint_shown = config.background.coexist_hint_shown;
    *config = meowody_core::Config::default();
    config.version = version;
    config.visible = visible;
    config.target_device = target_device;
    config.background.coexist_hint_shown = coexist_hint_shown;
    *config != before
}

fn merge_reset_undo_values(
    current: &serde_json::Value,
    before: &serde_json::Value,
    after: &serde_json::Value,
) -> serde_json::Value {
    if before == after {
        return current.clone();
    }
    match (current, before, after) {
        (serde_json::Value::Object(cur), serde_json::Value::Object(b), serde_json::Value::Object(a)) => {
            let mut out = cur.clone();
            let keys: std::collections::BTreeSet<&String> = b.keys().chain(a.keys()).collect();
            for key in keys {
                let null = serde_json::Value::Null;
                let merged = merge_reset_undo_values(
                    cur.get(key).unwrap_or(&null),
                    b.get(key).unwrap_or(&null),
                    a.get(key).unwrap_or(&null),
                );
                out.insert(key.clone(), merged);
            }
            serde_json::Value::Object(out)
        }
        _ => before.clone(),
    }
}

/// 撤销恢复默认：只把本次 reset 改过的字段还原到 `before`，保留 `current` 中其它字段的新值。
fn merge_reset_undo(
    current: &meowody_core::Config,
    before: &meowody_core::Config,
    after: &meowody_core::Config,
) -> meowody_core::Config {
    let (Ok(cur), Ok(b), Ok(a)) = (
        serde_json::to_value(current),
        serde_json::to_value(before),
        serde_json::to_value(after),
    ) else {
        return current.clone();
    };
    let merged = merge_reset_undo_values(&cur, &b, &a);
    serde_json::from_value(merged).unwrap_or_else(|_| current.clone())
}

fn store_reset_undo(
    hwnd: HWND,
    label: &str,
    notice: impl Into<String>,
    before: meowody_core::Config,
    after: meowody_core::Config,
    undoable: bool,
) {
    let ptr = unsafe { state_ptr(hwnd) };
    if let Some(state) = unsafe { ptr.as_mut() } {
        state.reset_undo_seq = state.reset_undo_seq.wrapping_add(1).max(1);
        state.reset_feedback_seq = state.reset_feedback_seq.wrapping_add(1);
        state.reset_notice = Some(notice.into());
        state.reset_undo = if undoable {
            Some(ResetUndo {
                token: state.reset_undo_seq,
                label: label.to_string(),
                before,
                after,
            })
        } else {
            None
        };
    }
}

/// 页面 `{type:"reset_page","page":"..."}`：当前页恢复默认（无确认弹窗，附可撤销提示条）。
fn on_page_reset(sender: &wv2::ICoreWebView2, value: &serde_json::Value, shared: &Arc<SettingsShared>, meta: &Meta) {
    let page = value.get("page").and_then(|v| v.as_str()).unwrap_or("");
    let Some(label) = page_reset_label(page) else {
        tracing::warn!("web_settings page_reset ignored page={page:?}");
        post_state(sender, shared, meta, "reject");
        return;
    };
    let before = shared.config();
    let mut draft = before.clone();
    let changed = apply_page_reset(&mut draft, page).unwrap_or(false);
    if changed {
        let applied = draft.clone();
        shared.update(|config| *config = applied);
        store_reset_undo(
            meta.hwnd(),
            label,
            format!("已恢复「{label}」默认设置，可撤销"),
            before,
            draft,
            true,
        );
    } else {
        store_reset_undo(
            meta.hwnd(),
            label,
            format!("「{label}」当前已是默认设置"),
            before,
            draft,
            false,
        );
    }
    tracing::info!("web_settings page_reset page={page} changed={changed}");
    post_state(sender, shared, meta, "reset");
}

fn on_reset_all(sender: &wv2::ICoreWebView2, shared: &Arc<SettingsShared>, meta: &Meta) {
    let before = shared.config();
    let mut draft = before.clone();
    let changed = apply_reset_all(&mut draft);
    if changed {
        let applied = draft.clone();
        shared.update(|config| *config = applied);
        store_reset_undo(
            meta.hwnd(),
            "全部设置",
            "已恢复全部默认设置，可撤销",
            before,
            draft,
            true,
        );
    } else {
        store_reset_undo(meta.hwnd(), "全部设置", "所有设置已是默认状态", before, draft, false);
    }
    tracing::info!("web_settings reset_all changed={changed}");
    post_state(sender, shared, meta, "reset_all");
}

fn on_undo_reset(sender: &wv2::ICoreWebView2, value: &serde_json::Value, shared: &Arc<SettingsShared>, meta: &Meta) {
    let token = value.get("token").and_then(|v| v.as_u64()).unwrap_or(0);
    let hwnd = meta.hwnd();
    let snapshot = {
        let ptr = unsafe { state_ptr(hwnd) };
        match unsafe { ptr.as_mut() } {
            Some(state) if state.reset_undo.as_ref().is_some_and(|u| u.token == token) => state.reset_undo.take(),
            _ => None,
        }
    };
    let Some(snapshot) = snapshot else {
        tracing::warn!("web_settings undo_reset rejected token={token}");
        post_state(sender, shared, meta, "reject");
        return;
    };
    let merged = merge_reset_undo(&shared.config(), &snapshot.before, &snapshot.after);
    let changed = shared.update(|config| *config = merged);
    {
        let ptr = unsafe { state_ptr(hwnd) };
        if let Some(state) = unsafe { ptr.as_mut() } {
            state.reset_feedback_seq = state.reset_feedback_seq.wrapping_add(1);
            state.reset_notice = Some(
                if changed {
                    "已撤销恢复默认，设置已还原"
                } else {
                    "当前设置无需还原"
                }
                .to_string(),
            );
        }
    }
    tracing::info!("web_settings undo_reset token={token} changed={changed}");
    post_state(sender, shared, meta, "undo_reset");
}

fn on_dismiss_reset_undo(
    sender: &wv2::ICoreWebView2,
    value: &serde_json::Value,
    shared: &Arc<SettingsShared>,
    meta: &Meta,
) {
    let token = value.get("token").and_then(|v| v.as_u64()).unwrap_or(0);
    {
        let ptr = unsafe { state_ptr(meta.hwnd()) };
        if let Some(state) = unsafe { ptr.as_mut() } {
            let matches = token == 0 || state.reset_undo.as_ref().map(|u| u.token == token).unwrap_or(true);
            if matches {
                state.reset_undo = None;
                state.reset_notice = None;
                state.reset_feedback_seq = state.reset_feedback_seq.wrapping_add(1);
            }
        }
    }
    post_state(sender, shared, meta, "dismiss_undo");
}

/// 页面 `{type:"set",key,value}`：校验 → `SettingsShared::update` → 回发最新 state。
fn on_page_set(sender: &wv2::ICoreWebView2, value: &serde_json::Value, shared: &Arc<SettingsShared>, meta: &Meta) {
    let key = value.get("key").and_then(|v| v.as_str()).unwrap_or("");
    let raw_value = value.get("value").cloned().unwrap_or(serde_json::Value::Null);
    match key {
        "avoid_icons" => {
            let Some(requested) = json_to_bool(&raw_value) else {
                tracing::warn!("web_settings message rejected key=avoid_icons reason=not_a_bool raw={raw_value}");
                post_state(sender, shared, meta, "reject");
                return;
            };
            let changed = shared.update(|config| config.avoid_icons = requested);
            tracing::info!("web_settings message applied key=avoid_icons value={requested} changed={changed}");
        }
        "keep_when_idle" => {
            let Some(requested) = json_to_bool(&raw_value) else {
                tracing::warn!("web_settings message rejected key=keep_when_idle reason=not_a_bool raw={raw_value}");
                post_state(sender, shared, meta, "reject");
                return;
            };
            let changed = shared.update(|config| config.background.keep_when_idle = requested);
            tracing::info!("web_settings message applied key=keep_when_idle value={requested} changed={changed}");
        }
        "hover_time" => {
            // 批次 6：媒体条「悬停显示时间」小字（默认关）；页面开关与 `lyrics.hover_time` 同源。
            let Some(requested) = json_to_bool(&raw_value) else {
                tracing::warn!("web_settings message rejected key=hover_time reason=not_a_bool raw={raw_value}");
                post_state(sender, shared, meta, "reject");
                return;
            };
            let changed = shared.update(|config| config.lyrics.hover_time = requested);
            tracing::info!("web_settings message applied key=hover_time value={requested} changed={changed}");
        }
        "theme" => {
            let Some(text) = raw_value.as_str() else {
                tracing::warn!("web_settings message rejected key=theme reason=not_a_string raw={raw_value}");
                post_state(sender, shared, meta, "reject");
                return;
            };
            let Some(mode) = ThemeMode::parse(text) else {
                tracing::warn!("web_settings message rejected key=theme reason=unknown_value raw={raw_value}");
                post_state(sender, shared, meta, "reject");
                return;
            };
            let changed = shared.update(|config| config.theme = mode);
            tracing::info!(
                "web_settings message applied key=theme value={} changed={changed}",
                mode.as_str()
            );
        }
        "background_material" => {
            let Some(text) = raw_value.as_str() else {
                tracing::warn!(
                    "web_settings message rejected key=background_material reason=not_a_string raw={raw_value}"
                );
                post_state(sender, shared, meta, "reject");
                return;
            };
            let Some(material) = BackgroundMaterial::parse(text) else {
                tracing::warn!(
                    "web_settings message rejected key=background_material reason=unknown_value raw={raw_value}"
                );
                post_state(sender, shared, meta, "reject");
                return;
            };
            let changed = shared.update(|config| config.background.material = material);
            tracing::info!(
                "web_settings message applied key=background_material value={} changed={changed}",
                material.as_str()
            );
        }
        "settings_backdrop" => {
            // v13：设置窗口背景三档（玻璃 / 磨砂 / 不透明，默认磨砂；自绘实时底图）。
            let Some(text) = raw_value.as_str() else {
                tracing::warn!(
                    "web_settings message rejected key=settings_backdrop reason=not_a_string raw={raw_value}"
                );
                post_state(sender, shared, meta, "reject");
                return;
            };
            let Some(mode) = SettingsBackdrop::parse(text) else {
                tracing::warn!(
                    "web_settings message rejected key=settings_backdrop reason=unknown_value raw={raw_value}"
                );
                post_state(sender, shared, meta, "reject");
                return;
            };
            let changed = shared.update(|config| config.settings_backdrop = mode);
            tracing::info!(
                "web_settings message applied key=settings_backdrop value={} changed={changed}",
                mode.as_str()
            );
            // 切档即时生效：不等 500ms `poll_changes`，立刻换底图画刷（不抓屏、不重建窗口）。
            let ptr = unsafe { state_ptr(meta.hwnd()) };
            if let Some(state) = unsafe { ptr.as_mut() } {
                state.sync_backdrop();
            }
        }
        key if key.starts_with("spectrum_") => {
            // 批次 5：先在副本上校验并夹取；失败（类型不对 / 未知值 / 未知键）时不改真实配置。
            let mut draft = shared.config();
            match apply_spectrum_set(&mut draft, key, &raw_value) {
                Ok(()) => {
                    let style = draft.spectrum.style.as_str();
                    let changed = shared.update(|config| *config = draft);
                    tracing::info!(
                        "web_settings message applied key={key} value={raw_value} changed={changed} spectrum_style={style}"
                    );
                }
                Err(reason) => {
                    tracing::warn!("web_settings message rejected key={key:?} reason={reason} raw={raw_value}");
                    post_state(sender, shared, meta, "reject");
                    return;
                }
            }
        }
        key if key.starts_with("media_bar_") => {
            // 批次 7（精简）：媒体条光效（仅封面柔光；歌词护罩已删除，旧键按 unknown_key 拒绝）。
            // 只在副本上校验，失败不改真实配置。
            let mut draft = shared.config();
            match apply_media_bar_set(&mut draft, key, &raw_value) {
                Ok(()) => {
                    let changed = shared.update(|config| *config = draft);
                    tracing::info!("web_settings message applied key={key} value={raw_value} changed={changed}");
                }
                Err(reason) => {
                    tracing::warn!("web_settings message rejected key={key:?} reason={reason} raw={raw_value}");
                    post_state(sender, shared, meta, "reject");
                    return;
                }
            }
        }
        key if key.starts_with("lyrics_") => {
            // 批次 8：歌词页（显示/离线/繁简、文本过滤、逐字擦亮、对齐与居中）。只在副本上校验，
            // 失败（类型不对 / 未知值 / 未知键）时不改真实配置。
            let mut draft = shared.config();
            match apply_lyrics_set(&mut draft, key, &raw_value) {
                Ok(()) => {
                    let changed = shared.update(|config| *config = draft);
                    tracing::info!("web_settings message applied key={key} value={raw_value} changed={changed}");
                }
                Err(reason) => {
                    tracing::warn!("web_settings message rejected key={key:?} reason={reason} raw={raw_value}");
                    post_state(sender, shared, meta, "reject");
                    return;
                }
            }
        }
        key if key.starts_with("layout_") => {
            if !apply_draft_set(sender, shared, meta, key, &raw_value, apply_layout_set) {
                return;
            }
        }
        key if key.starts_with("background_") => {
            if !apply_draft_set(sender, shared, meta, key, &raw_value, apply_background_set) {
                return;
            }
        }
        key if key.starts_with("hotkeys_") => {
            if !apply_draft_set(sender, shared, meta, key, &raw_value, apply_hotkeys_set) {
                return;
            }
        }
        key if key.starts_with("media_sources_") => {
            if !apply_draft_set(sender, shared, meta, key, &raw_value, apply_media_sources_set) {
                return;
            }
        }
        key if key.starts_with("diagnostics_") => {
            if !apply_draft_set(sender, shared, meta, key, &raw_value, apply_diagnostics_set) {
                return;
            }
        }
        other => {
            tracing::warn!("web_settings message rejected key={other:?} reason=unknown_key");
            post_state(sender, shared, meta, "reject");
            return;
        }
    }
    post_state(sender, shared, meta, "apply");
    unsafe {
        let ptr = state_ptr(meta.hwnd());
        if let Some(state) = ptr.as_mut() {
            state.seen_diagnostics = shared.diagnostics();
            state.last_state_post = Some(Instant::now());
        }
    }
}

/// 页面导航完成：记录 `nav_ms` / 成败；成功则立即下发一次 state（页面若先收到它也不会白屏）。
fn on_navigation_completed(
    sender: Option<&wv2::ICoreWebView2>,
    args: Option<&wv2::ICoreWebView2NavigationCompletedEventArgs>,
    shared: &Arc<SettingsShared>,
    meta: &Meta,
) {
    let Some(args) = args else {
        return;
    };
    let mut success = windows061::core::BOOL(0);
    let _ = unsafe { args.IsSuccess(&mut success) };
    let mut status = wv2::COREWEBVIEW2_WEB_ERROR_STATUS::default();
    let _ = unsafe { args.WebErrorStatus(&mut status) };
    let navigation_ms = meta.created.elapsed().as_millis() as u64;
    let hwnd = meta.hwnd();
    let ptr = unsafe { state_ptr(hwnd) };
    if let Some(state) = unsafe { ptr.as_mut() } {
        state.navigation_ms = Some(navigation_ms);
    }
    tracing::info!(
        "web_settings navigation_completed nav_ms={navigation_ms} success={} web_error_status={}",
        success.as_bool(),
        status.0
    );
    if success.as_bool()
        && let Some(webview) = sender
    {
        post_state(webview, shared, meta, "navigation_completed");
    }
}

// ============================================================================
// v2.1 B3：effective 生效计算（纯函数，可单测）
// ============================================================================

/// 从 `meta.edge` 解析任务栏方向（未知 / 空按底部横排兜底）。
fn edge_from_ui_meta(ui_meta: &crate::settings::SettingsUiMeta) -> meowody_core::TaskbarEdge {
    match ui_meta.edge.as_str() {
        "left" => meowody_core::TaskbarEdge::Left,
        "right" => meowody_core::TaskbarEdge::Right,
        "top" => meowody_core::TaskbarEdge::Top,
        _ => meowody_core::TaskbarEdge::Bottom,
    }
}

/// 设置页生效计算用布局（96 DPI、480×48 基准；传入竖排方向时由 `compute_layout` 给出 48×480）。
fn preview_layout(config: &meowody_core::Config, edge: meowody_core::TaskbarEdge) -> meowody_core::LayoutOutput {
    let cur = i32::from(config.lyric_cur_epx);
    let next = (cur - 3).max(1);
    meowody_core::compute_layout(&meowody_core::LayoutInput {
        edge,
        dpi: meowody_core::BASE_DPI,
        host_len_px: meowody_core::HOST_LEN_EPX,
        host_thickness_px: meowody_core::SHORT_EDGE_EPX,
        lyrics_visible: true,
        lyric_cur_epx: cur,
        lyric_next_epx: next,
        spacing: config.lyrics.spacing,
    })
}

/// 设置页生效计算用渲染上下文（与原生 `session.rs` 的 `RenderContext` 字段一一对应）。
fn preview_context(
    config: &meowody_core::Config,
    theme_dark: bool,
    ui_meta: &crate::settings::SettingsUiMeta,
    edge: meowody_core::TaskbarEdge,
) -> meowody_core::RenderContext {
    let tier = if ui_meta.reduce_motion {
        meowody_core::appearance::MotionTier::Reduced
    } else {
        meowody_core::appearance::MotionTier::Full
    };
    let backdrop_alpha = if config.background.material == BackgroundMaterial::Frosted {
        1.0
    } else {
        0.0
    };
    meowody_core::RenderContext {
        scene: config.media_bar.scene,
        theme_dark,
        edge,
        dpi: meowody_core::BASE_DPI,
        material: config.background.material,
        has_media: true,
        backdrop_alpha,
        motion_tier: tier,
        high_contrast: ui_meta.high_contrast,
        reduced_transparency: false,
        playing: false,
    }
}

/// `effective.spectrum.color_rgb` 的输入前景色：`cover` 用设置页内置封面主色
/// [`SETTINGS_COVER_ACCENT`]，`foreground` 用歌词 lit 色。
///
/// core 的 `resolve_spectrum` 把 `Foreground` 原样映射到该参数、`Cover` 回退到它；真正的封面像素
/// 取色在应用层完成（设置页不读封面图像，也不再做封面色染色）。
fn resolved_spectrum_rgb(config: &meowody_core::Config, cover_accent: [u8; 3]) -> [u8; 3] {
    match config.spectrum.color_source {
        SpectrumColorSource::Cover => cover_accent,
        SpectrumColorSource::Foreground => config.lyrics.karaoke.lit_color.rgb(),
    }
}

/// `effective.spectrum.color_rgb` 在 `cover` 取色来源下使用的内置封面主色。
///
/// 取值与原 `meowody_core::preview::EXAMPLE_COVER_ACCENT` 完全相同（`[126, 202, 218]`），
/// 保证 `effective.spectrum.color_rgb` 的取值不变；不再依赖仅预览用途的 core 预览函数。
const SETTINGS_COVER_ACCENT: [u8; 3] = [126, 202, 218];

fn rect_json(r: meowody_core::Rect) -> serde_json::Value {
    serde_json::json!([r.x, r.y, r.w, r.h])
}

fn rgba_json(c: meowody_core::appearance::Rgba) -> serde_json::Value {
    serde_json::json!({
        "r": c.r,
        "g": c.g,
        "b": c.b,
        "a": c.a,
        "css": format!("rgba({}, {}, {}, {:.3})", c.r, c.g, c.b, c.a as f32 / 255.0),
    })
}

fn rgb_css(rgb: [u8; 3]) -> String {
    format!("rgb({}, {}, {})", rgb[0], rgb[1], rgb[2])
}

fn timing_json(t: meowody_core::TransitionTiming) -> serde_json::Value {
    // v2.6.0 歌词弹性动画：弹簧过渡 + 两级错峰（D 为档位时长 180 / 300 / 480 ms）。
    // 弹簧感知时长 response_ms = 0.72D、阻尼比 damping_ratio = 1.0（临界阻尼，无过冲）、
    // 单行收敛 settle_ms = response_ms × 1.25（= 0.90D）；
    // 新行 L1 启动延迟 enter_delay_ms = 0.34D、L2 错峰延迟 stagger_ms = 0.12D；
    // 旧行离场位移 exit_shift_epx = 6 Epx、新行入场起始偏移 enter_shift_epx = 12 Epx；
    // total_ms = enter_delay_ms + stagger_ms + settle_ms（L2 完全收敛时刻）。
    serde_json::json!({
        "response_ms": t.response_ms,
        "damping_ratio": t.damping_ratio,
        "settle_ms": t.settle_ms,
        "enter_delay_ms": t.enter_delay_ms,
        "stagger_ms": t.stagger_ms,
        "exit_shift_epx": t.exit_shift_epx,
        "enter_shift_epx": t.enter_shift_epx,
        "total_ms": t.total_ms(),
    })
}

/// v2.1 B3：完整 `effective` JSON（UI_SPEC §2.1 / §5.5）。
///
/// 由 `EffectiveRule`（`resolve_lyrics` / `resolve_spectrum`）按当前配置 + 真实方向 / 动效档算出；
/// 设置页只消费这一份结果，不在 JS 里重写第二套公式。歌词护罩字段已整体删除（保留自动柔罩 `scrim`）。
fn build_effective_json(
    config: &meowody_core::Config,
    theme_dark: bool,
    ui_meta: &crate::settings::SettingsUiMeta,
) -> serde_json::Value {
    let edge = edge_from_ui_meta(ui_meta);
    let ctx = preview_context(config, theme_dark, ui_meta, edge);
    let lay_v = preview_layout(config, edge);
    let eff = meowody_core::resolve_lyrics(config, &ctx, &lay_v);
    let lay_h = preview_layout(config, meowody_core::TaskbarEdge::Bottom);
    let eff_h = meowody_core::resolve_lyrics(config, &ctx, &lay_h);
    let spec_rgb = resolved_spectrum_rgb(config, SETTINGS_COVER_ACCENT);
    let spec = meowody_core::resolve_spectrum(config, &ctx, &lay_v, spec_rgb);
    let duration = config.lyrics.motion.duration;
    let leg = eff.legibility;
    let leg_h = eff_h.legibility;
    let scrim_css = format!(
        "rgba({}, {}, {}, {:.3})",
        leg.scrim.rgb[0], leg.scrim.rgb[1], leg.scrim.rgb[2], leg.scrim.alpha
    );
    let polarity = match leg.polarity {
        meowody_core::BackingPolarity::Dark => "dark",
        meowody_core::BackingPolarity::Light => "light",
    };
    let base_alpha = meowody_core::background_base_alpha(config.background.strength);
    let texture_alpha =
        meowody_core::background_texture_alpha(config.background.strength, config.background.texture_opacity);
    serde_json::json!({
        "direction": {
            "edge": ui_meta.edge,
            "label": ui_meta.direction_label,
            "vertical": ui_meta.vertical,
        },
        "motion": {
            "tier": if ui_meta.reduce_motion { "reduced" } else { "full" },
            "reduce_motion": ui_meta.reduce_motion,
            "high_contrast": ui_meta.high_contrast,
        },
        "lyrics": {
            "enabled": config.lyrics.enabled,
            "karaoke_enabled": config.lyrics.karaoke.enabled && config.lyrics.enabled,
            "font_epx": {
                "cur": i32::from(config.lyric_cur_epx),
                "next": i32::from(config.lyric_cur_epx.saturating_sub(3)),
            },
            "font_px": { "cur": eff.font_px.0, "next": eff.font_px.1 },
            "cur_slot": rect_json(eff.cur_slot),
            "next_slot": rect_json(eff.next_slot),
            "ink_lit": rgba_json(eff.ink_lit),
            "ink_rest": rgba_json(eff.ink_rest),
            "ink_next": rgba_json(eff.ink_next),
            "next_medium_weight": eff.next_medium_weight,
            "legibility": {
                "bg_est": leg.bg_est,
                "bg_est_css": rgb_css(leg.bg_est),
                "polarity": polarity,
                "scrim": {
                    "rgb": leg.scrim.rgb,
                    "alpha": leg.scrim.alpha,
                    "pad_epx": leg.scrim.pad_epx,
                    "feather_epx": leg.scrim.feather_epx,
                    "css": scrim_css,
                },
                "contrast_on_bg": leg.contrast_on_bg,
                "contrast_with_scrim": leg.contrast_with_scrim,
            },
            "line_transition": {
                "single": timing_json(eff.line_transition.single),
                "paired": timing_json(eff.line_transition.paired),
            },
            "transition_enabled": config.lyrics.motion.transition_enabled,
            "duration": duration.as_str(),
    // v2.2 L1「接力」：成对行与单行同表同 D（现行短 180 / 标准 300 / 长 480 ms），不再用旧 paired 档。
            "duration_ms": { "single": duration.duration_ms(false), "paired": duration.duration_ms(false) },
            "feather_percent": config.lyrics.karaoke.feather_percent,
            "align": config.lyrics.layout.alignment.as_str(),
            "center_last_only": config.lyrics.layout.center_last_only,
            // P1：`center_last_only` 只在两行之间（交叉轴）居中；主轴始终按 `align`，不再改成居中。
            "center_last_cross": config.lyrics.layout.center_last_only
                && config.lyrics.layout.alignment != LyricAlignment::Center,
            "animate_centering": config.lyrics.layout.animate_centering,
            "horizontal": {
                "cur_slot": rect_json(eff_h.cur_slot),
                "next_slot": rect_json(eff_h.next_slot),
                "bg_est": leg_h.bg_est,
            },
        },
        "spectrum": {
            "enabled": config.spectrum.enabled,
            "style": config.spectrum.style.as_str(),
            "rect": rect_json(spec.rect),
            "vertical": spec.vertical,
            "baseline_edge": match spec.baseline_edge {
                meowody_core::PhysicalEdge::Bottom => "bottom",
                meowody_core::PhysicalEdge::Top => "top",
                meowody_core::PhysicalEdge::Left => "left",
                meowody_core::PhysicalEdge::Right => "right",
            },
            "color_rgb": spec.color_rgb,
            "color_css": rgb_css(spec.color_rgb),
            "growth_px": spec.growth_px,
            "band_count": spec.band_count,
        },
        "background": {
            "material": config.background.material.as_str(),
            "style": config.background.style.effective().as_str(),
            "strength_percent": config.background.strength,
            "texture_opacity_percent": config.background.texture_opacity,
            "base_layer": config.background.base_layer,
            "cover_texture": config.background.cover_texture,
            "base_alpha": base_alpha,
            "texture_alpha": texture_alpha,
            "layers_active": config.background.material == BackgroundMaterial::Frosted,
        },
    })
}

// ============================================================================
// 状态序列化 / 输入校验（纯函数，可单测）
// ============================================================================

/// 组装 Rust → 页面的 state JSON。`config` 永远取 `SettingsShared::config()` 的真值。
#[cfg(test)]
fn build_state_json(
    config: &meowody_core::Config,
    meta: &Meta,
    theme_dark: bool,
    maximized: bool,
    save: &SaveState,
    reason: &str,
) -> String {
    let ui_meta = crate::settings::SettingsUiMeta::default();
    build_state_json_with_diagnostics(
        config,
        meta,
        theme_dark,
        maximized,
        save,
        reason,
        "",
        &PathBuf::new(),
        &undo_state_json(None, None, 0),
        &ui_meta,
    )
}

// 9 个参数是 state JSON 的 9 个独立来源（配置 / 窗口元数据 / 保存态 / 诊断 / 撤销栈），
// 全部由 `build_state_json` 与回调处以固定顺序传入；打包成结构体只会增加转发样板。
#[allow(clippy::too_many_arguments)]
fn build_state_json_with_diagnostics(
    config: &meowody_core::Config,
    meta: &Meta,
    theme_dark: bool,
    maximized: bool,
    save: &SaveState,
    reason: &str,
    diagnostics_text: &str,
    log_dir: &Path,
    undo: &serde_json::Value,
    ui_meta: &crate::settings::SettingsUiMeta,
) -> String {
    let mut config_obj = serde_json::json!({
            "theme": config.theme.as_str(),
            "background_material": config.background.material.as_str(),
            "settings_backdrop": config.settings_backdrop.as_str(),
            "keep_when_idle": config.background.keep_when_idle,
            "avoid_icons": config.avoid_icons,
            // 批次 6：「媒体条与布局」卡片的「悬停显示时间」开关（默认关，与 `lyrics.hover_time` 同源）。
            "hover_time": config.lyrics.hover_time,
            // 批次 5：频谱页（取色来源 + 四参数 + 相对增益）。
            // 批次 7 精简后媒体条场景固定为静水：`media_bar_scene` 仅作只读诊断摘要字段保留
            // （页面不再有场景选择/场景复位）；可写的媒体条开关只剩封面柔光（歌词护罩已删除）。
            "media_bar_scene": config.media_bar.scene.as_str(),
            "media_bar_cover_glow": config.media_bar.cover_glow,
            "spectrum_enabled": config.spectrum.enabled,
            "spectrum_style": config.spectrum.style.as_str(),
            "spectrum_color_source": config.spectrum.color_source.as_str(),
            "spectrum_band_count": config.spectrum.band_count,
            "spectrum_height_percent": config.spectrum.height_percent,
            "spectrum_sensitivity_percent": config.spectrum.sensitivity_percent,
            "spectrum_sample_hz": config.spectrum.sample_hz,
            "spectrum_relative_gain": config.spectrum.relative_gain,
            "spectrum_capture_source": config.spectrum.capture_source.as_str(),
            // 批次 8：歌词页（显示 / 离线 / 繁简转换、文本过滤、逐字擦亮、对齐与居中）。
            "lyrics_enabled": config.lyrics.enabled,
            "lyrics_offline": config.lyrics.offline,
            "lyrics_conversion": config.lyrics.conversion.as_str(),
            "lyrics_filter_credits": config.lyrics.text.filter_credits,
            "lyrics_filter_placeholders": config.lyrics.text.filter_placeholders,
            "lyrics_hide_kana": config.lyrics.text.hide_kana_annotations,
            "lyrics_hide_brackets": config.lyrics.text.hide_bracket_annotations,
            "lyrics_cache_no_lyrics": config.lyrics.cache_no_lyrics,
            "lyrics_karaoke_enabled": config.lyrics.karaoke.enabled,
            "lyrics_feather_percent": config.lyrics.karaoke.feather_percent,
            "lyrics_lit_color": config.lyrics.karaoke.lit_color.as_str(),
            "lyrics_rest_color": config.lyrics.karaoke.rest_color.as_str(),
            "lyrics_lit_opacity": config.lyrics.karaoke.lit_opacity,
            "lyrics_rest_opacity": config.lyrics.karaoke.rest_opacity,
            "lyrics_alignment": config.lyrics.layout.alignment.as_str(),
            "lyrics_center_last_only": config.lyrics.layout.center_last_only,
            "lyrics_animate_centering": config.lyrics.layout.animate_centering,
    });
    let batch9_config = serde_json::json!({
            // 批次 9：布局页（字号、间距档位与微调、歌词框宽、错开、留白、末端渐隐、整列滚动与时长）。
            "layout_font_epx": config.lyric_cur_epx,
            "layout_spacing_preset": config.lyrics.spacing.preset.as_str(),
            "layout_cover_spectrum_gap": config.lyrics.spacing.cover_spectrum_gap_epx,
            "layout_spectrum_lyrics_gap": config.lyrics.spacing.spectrum_lyrics_gap_epx,
            "layout_box_width": config.lyrics.spacing.lyric_box_width_epx,
            "layout_next_line_offset": config.lyrics.spacing.next_line_offset_epx,
            "layout_cover_margin": config.lyrics.spacing.cover_margin_epx,
            "layout_edge_fade": config.lyrics.spacing.lyric_edge_fade_epx,
            "layout_transition_enabled": config.lyrics.motion.transition_enabled,
            "layout_motion_duration": config.lyrics.motion.duration.as_str(),
            // 批次 9：背景页补充层次字段（材质 / 空闲沿用 background_material / keep_when_idle）。
            "background_base_layer": config.background.base_layer,
            "background_cover_texture": config.background.cover_texture,
            "background_texture_opacity": config.background.texture_opacity,
            "background_strength": config.background.strength,
            "background_style": config.background.style.effective().as_str(),
            // 批次 9：快捷键与诊断页。
            "hotkeys_enabled": config.hotkeys.enabled,
            // S6：播放来源页（自动选择模式 / 偏好应用 / 白名单 / 持久化手选）。
            "media_sources_selection": match &config.media_sources.selection {
                SourceSelectionMode::Automatic => "automatic",
                SourceSelectionMode::LatestSession => "latest",
                SourceSelectionMode::PreferredApplication { .. } => "preferred",
            },
            "media_sources_preferred_source": match &config.media_sources.selection {
                SourceSelectionMode::PreferredApplication { source_id } => source_id.as_str(),
                _ => "",
            },
            "media_sources_whitelist_enabled": config.media_sources.whitelist_enabled,
            "media_sources_allowed_sources": config.media_sources.allowed_sources,
            "media_sources_manual_source": config.media_sources.manual_source.as_deref().unwrap_or(""),
            "diagnostics_enabled": config.diagnostics.enabled,
            "diagnostics_to_log": config.diagnostics.to_log,
    });
    // 歌词升级 v15（v2.8.0）：单独成块，避免主 json! 字面量递归层数超限。
    let lyrics_v15_config = serde_json::json!({
            "lyrics_source_netease": lyrics_source_enabled(config, LYRICS_SOURCE_NETEASE),
            "lyrics_source_qq": lyrics_source_enabled(config, LYRICS_SOURCE_QQ),
            "lyrics_source_kugou": lyrics_source_enabled(config, LYRICS_SOURCE_KUGOU),
            "lyrics_source_soda": lyrics_source_enabled(config, LYRICS_SOURCE_SODA),
            "lyrics_prefer_word_by_word": config.lyrics.sources.prefer_word_by_word,
            "lyrics_online_rule": lyrics_online_rule_str(config.lyrics.sources.online_rule),
            "lyrics_source_priority": format_lyrics_source_priority(&config.lyrics.sources.priority),
            "lyrics_pipeline_v2": config.lyrics.pipeline_v2,
            "lyrics_local_directories": format_lyrics_local_directories(&config.lyrics.local.directories),
            "lyrics_local_mode": lyrics_local_mode_str(config.lyrics.local.mode),
            "lyrics_bilingual_coexist": config.lyrics.bilingual.keep_translation_with_romanization,
            "lyrics_retry_budget": config.lyrics.retry_budget,
    });
    if let Some(base) = config_obj.as_object_mut() {
        for extra in [&batch9_config, &lyrics_v15_config] {
            if let Some(extra) = extra.as_object() {
                for (key, value) in extra {
                    base.insert(key.clone(), value.clone());
                }
            }
        }
    }
    let media_sources_meta = serde_json::json!({
        "selected_key": ui_meta.media_sources.selected_key,
        "manual": ui_meta.media_sources.manual,
        "manual_source": ui_meta.media_sources.manual_source,
        "waiting_manual": ui_meta.media_sources.waiting_manual,
        "candidates": ui_meta.media_sources.candidates.iter().map(|candidate| serde_json::json!({
            "key": candidate.key,
            "source_id": candidate.source_id,
            "source_app_id": candidate.source_app_id,
            "title": candidate.title,
            "artist": candidate.artist,
            "playing": candidate.playing,
            "recovering": candidate.recovering,
            "allowed": candidate.allowed,
            "selected": candidate.selected,
        })).collect::<Vec<_>>(),
    });
    let state = serde_json::json!({
        "type": "state",
        "reason": reason,
        "config": config_obj,
        // v2.4.0 真透明：底图路线（composition / accent / solid）——页面据此在顶部明示降级。
        "backdrop_route": backdrop_route_static(),
        "meta": {
            "runtime_version": meta.runtime_version.as_str(),
            "theme": if theme_dark { "dark" } else { "light" },
            "theme_mode": config.theme.as_str(),
            "version": env!("CARGO_PKG_VERSION"),
            "build_version": env!("CARGO_PKG_VERSION"),
            "maximized": maximized,
            "debug_port": meta.debug_port.as_deref(),
            "log_dir": log_dir.to_string_lossy(),
            "protocol": PROTOCOL_VERSION,
            // v2.1 U11 基础字段：真实方向 / 动效档 / 高对比 / 热键状态。
            "edge": ui_meta.edge.as_str(),
            "direction_label": ui_meta.direction_label.as_str(),
            "vertical": ui_meta.vertical,
            "reduce_motion": ui_meta.reduce_motion,
            "high_contrast": ui_meta.high_contrast,
            "hotkey_status": ui_meta.hotkey_status.as_str(),
            "hotkeys_registered": ui_meta.hotkeys_registered,
            "hotkeys_total": ui_meta.hotkeys_total,
            "media_sources": media_sources_meta,
        },
        // v2.1 B3：单一生效真源（歌词/频谱/背景全部由 Rust 算真值）；previews 已整体删除。
        "effective": build_effective_json(config, theme_dark, ui_meta),
        "diagnostics_text": diagnostics_text,
        "reset_undo": undo.clone(),
        "save": {
            "state": save.as_str(),
            "message": save.message(),
        },
    });
    state.to_string()
}

/// 保存状态指纹：`state|message`。保存状态变化不改变 revision，轮询时用它比较。
fn save_fingerprint(save: &SaveState) -> String {
    format!("{}|{}", save.as_str(), save.message().unwrap_or(""))
}

type SetApplier = fn(&mut meowody_core::Config, &str, &serde_json::Value) -> Result<(), &'static str>;

fn apply_draft_set(
    sender: &wv2::ICoreWebView2,
    shared: &Arc<SettingsShared>,
    meta: &Meta,
    key: &str,
    raw: &serde_json::Value,
    apply: SetApplier,
) -> bool {
    let mut draft = shared.config();
    match apply(&mut draft, key, raw) {
        Ok(()) => {
            let changed = shared.update(|config| *config = draft);
            tracing::info!("web_settings message applied key={key} value={raw} changed={changed}");
            true
        }
        Err(reason) => {
            tracing::warn!("web_settings message rejected key={key:?} reason={reason} raw={raw}");
            post_state(sender, shared, meta, "reject");
            false
        }
    }
}

/// 把页面/外部传来的 JSON 数字（或数字字符串）转成整数；非数值返回 `None`。
fn json_to_int(value: &serde_json::Value) -> Option<i64> {
    match value {
        serde_json::Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().filter(|v| v.is_finite()).map(|v| v.round() as i64)),
        serde_json::Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// 把页面/外部传来的 JSON 布尔（或 0/1 数字）转成 bool；其它返回 `None`。
fn json_to_bool(value: &serde_json::Value) -> Option<bool> {
    match value {
        serde_json::Value::Bool(value) => Some(*value),
        serde_json::Value::Number(number) => number.as_i64().map(|v| v != 0),
        _ => None,
    }
}

/// 频谱页 `set` 消息的纯函数应用层（可单测）：校验 → 写值 → `SpectrumConfig::clamp()` 夹取。
///
/// 只处理 `spectrum_*` 键；返回 `Err(reason)` 时不改配置（调用方传入的是副本）。
/// 数值型参数越界不报错，而是夹回合法区间（与配置加载时的 [`SpectrumConfig::clamp`] 一致）。
fn apply_spectrum_set(
    config: &mut meowody_core::Config,
    key: &str,
    raw: &serde_json::Value,
) -> Result<(), &'static str> {
    match key {
        "spectrum_enabled" => {
            config.spectrum.enabled = json_to_bool(raw).ok_or("not_a_bool")?;
        }
        "spectrum_relative_gain" => {
            config.spectrum.relative_gain = json_to_bool(raw).ok_or("not_a_bool")?;
        }
        "spectrum_style" => {
            let text = raw.as_str().ok_or("not_a_string")?;
            config.spectrum.style = SpectrumStyle::parse(text).ok_or("unknown_value")?;
        }
        "spectrum_color_source" => {
            let text = raw.as_str().ok_or("not_a_string")?;
            config.spectrum.color_source = SpectrumColorSource::parse(text).ok_or("unknown_value")?;
        }
        "spectrum_band_count" => {
            config.spectrum.band_count = json_to_int(raw).ok_or("not_an_integer")?.clamp(0, 255) as u8;
            config.spectrum.clamp();
        }
        "spectrum_height_percent" => {
            config.spectrum.height_percent = json_to_int(raw).ok_or("not_an_integer")?.clamp(0, 255) as u8;
            config.spectrum.clamp();
        }
        "spectrum_sensitivity_percent" => {
            // 灵敏度合法区间以 core 常量为单一来源（当前 10..=150，默认 100）；越界夹取、非整数拒绝。
            let requested = json_to_int(raw).ok_or("not_an_integer")?;
            config.spectrum.sensitivity_percent = requested.clamp(
                i64::from(SPECTRUM_SENSITIVITY_MIN_PERCENT),
                i64::from(SPECTRUM_SENSITIVITY_MAX_PERCENT),
            ) as u8;
            config.spectrum.clamp();
        }
        "spectrum_sample_hz" => {
            config.spectrum.sample_hz = json_to_int(raw).ok_or("not_an_integer")?.clamp(0, 255) as u8;
            config.spectrum.clamp();
        }
        "spectrum_capture_source" => {
            let text = raw.as_str().ok_or("not_a_string")?;
            config.spectrum.capture_source = SpectrumCaptureSource::parse(text).ok_or("unknown_value")?;
        }
        _ => return Err("unknown_key"),
    }
    Ok(())
}

/// 媒体条光效（批次 7 精简后）`set` 消息的纯函数应用层（可单测）：校验 → 写 `[media_bar]` 的封面柔光。
///
/// 只处理 `media_bar_*` 键；返回 `Err(reason)` 时不改配置（调用方传入的是副本）。
/// 只改 `media_bar`，**不**触碰 `spectrum.style` / `background` / `theme` 等其它字段。
/// 媒体条场景固定为静水、底边声波叠加层与歌词护罩已删除：`media_bar_scene` /
/// `media_bar_bottom_wave` / `media_bar_lyric_shroud` 不再是可写键（按 `unknown_key` 拒绝）。
fn apply_media_bar_set(
    config: &mut meowody_core::Config,
    key: &str,
    raw: &serde_json::Value,
) -> Result<(), &'static str> {
    match key {
        "media_bar_cover_glow" => {
            config.media_bar.cover_glow = json_to_bool(raw).ok_or("not_a_bool")?;
        }
        _ => return Err("unknown_key"),
    }
    Ok(())
}

// ---- 批次 8：歌词页（state / set / reset 的纯函数层）-----------------------------------------

/// 批次 8：逐字擦亮过渡带宽度（占一个字号 em 的百分比）的合法档位，升序。
/// 顺序与页面 `data-lyrics-feather` 的 7 个按钮一致。
const LYRICS_FEATHER_STEPS: [u8; 7] = [0, 5, 10, 15, 20, 30, 50];
/// 批次 8：已唱 / 未唱层不透明度的合法档位（百分比），升序。**不夹取**：档位外一律拒绝。
const LYRICS_OPACITY_LEVELS: [u8; 7] = [30, 50, 60, 70, 80, 90, 100];
/// 严格整数转换（批次 8 的 `lyrics_feather_percent` / `lyrics_*_opacity`）：
/// 只接受整数；`50.0` 这类**值为整数**的浮点也接受，但**不四舍五入**（`50.5` → `None`），
/// 与 [`json_to_int`] 的「取整」协议区分开——歌词页要求「非整数拒绝」。
fn json_to_integral_int(value: &serde_json::Value) -> Option<i64> {
    match value {
        serde_json::Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                Some(int)
            } else {
                let float = number.as_f64()?;
                (float.is_finite() && float.fract() == 0.0 && float >= i64::MIN as f64 && float < i64::MAX as f64)
                    .then_some(float as i64)
            }
        }
        serde_json::Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// 批次 8：把请求的过渡带宽度（整数百分比）吸附到 [`LYRICS_FEATHER_STEPS`] 中最近的一档。
///
/// 先夹到 `[0, 50]`（越界 → 0 / 50），再取最近档；距离并列时取**较小**档。
/// 例：`7 → 5`、`8 → 10`、`25 → 20`（并列 20/30 取 20）、`40 → 30`（并列 30/50 取 30）、
/// `-20 → 0`、`999 → 50`。
fn snap_lyrics_feather_percent(requested: i64) -> u8 {
    let min = LYRICS_FEATHER_STEPS[0] as i64;
    let max = LYRICS_FEATHER_STEPS[LYRICS_FEATHER_STEPS.len() - 1] as i64;
    let clamped = requested.clamp(min, max);
    let mut best = LYRICS_FEATHER_STEPS[0];
    let mut best_distance = i64::MAX;
    for step in LYRICS_FEATHER_STEPS {
        let distance = (clamped - step as i64).abs();
        // 严格小于：档位升序遍历，并列时保留先遇到的（较小）档。
        if distance < best_distance {
            best = step;
            best_distance = distance;
        }
    }
    best
}

/// 批次 8（解耦）：解析 `lyrics_lit_opacity` / `lyrics_rest_opacity` 的原始 JSON 值。
///
/// 不透明度现在是「绝对百分比」（批次 8 与主题解耦后不再有「跟随主题」档）：
/// - 整数且属于 [`LYRICS_OPACITY_LEVELS`] → `Ok(level)`；
/// - 整数但不在档位内（含负数、>100）→ `Err("not_a_level")`，**不夹取**；
/// - 其余（`null`、小数、布尔、数组、对象、非数字字符串、旧的 `"theme"`）→
///   `Err("not_an_integer")`。
fn parse_lyrics_opacity(raw: &serde_json::Value) -> Result<u8, &'static str> {
    let requested = json_to_integral_int(raw).ok_or("not_an_integer")?;
    match u8::try_from(requested)
        .ok()
        .filter(|level| LYRICS_OPACITY_LEVELS.contains(level))
    {
        Some(level) => Ok(level),
        None => Err("not_a_level"),
    }
}

/// 批次 8：歌词页 `set` 消息的纯函数应用层（可单测）：校验 → 写 `config.lyrics` 对应字段。
///
/// 只处理 `lyrics_*` 键；返回 `Err(reason)` 时不改配置（调用方传入的是副本）。
/// - 布尔键走 [`json_to_bool`]；枚举键走 `parse`（`ConversionMode` / `LyricAlignment` /
///   `LyricColorPreset`；颜色预设集合由 `LyricColorPreset::parse` 动态决定，当前 12 色），
///   非字符串 → `not_a_string`，未知取值 → `unknown_value`；
/// - `lyrics_feather_percent`：整数（[`json_to_integral_int`]）→ [`snap_lyrics_feather_percent`]
///   吸附（越界整数夹取，不算坏值）；非整数 → `not_an_integer`；
/// - `lyrics_lit_opacity` / `lyrics_rest_opacity`：[`parse_lyrics_opacity`]（七级档位、
///   不夹取、无「跟随主题」；解耦后为绝对百分比）；
/// - v15 新键：来源开关（[`set_lyrics_source_enabled`]，写回时按稳定顺序归一化）、
///   `lyrics_online_rule` / `lyrics_local_mode`（非字符串 → `not_a_string`，未知取值 →
///   `unknown_value`）、`lyrics_source_priority`（[`parse_lyrics_source_priority`]）、
///   `lyrics_local_directories`（[`parse_lyrics_local_directories`]）、
///   `lyrics_retry_budget`（[`parse_lyrics_retry_budget`]）；
/// - 其它 `lyrics_*` 键 → `Err("unknown_key")`。
///
/// 只写歌词页字段（`enabled` / `offline` / `conversion` / `text` / `karaoke` / `layout` /
/// `cache_no_lyrics` / `sources` / `local` / `bilingual` / `retry_budget` / `pipeline_v2`），
/// 不触碰 `spacing` / `motion` / `hover_time`。
fn apply_lyrics_set(config: &mut meowody_core::Config, key: &str, raw: &serde_json::Value) -> Result<(), &'static str> {
    match key {
        "lyrics_enabled" => config.lyrics.enabled = json_to_bool(raw).ok_or("not_a_bool")?,
        "lyrics_offline" => config.lyrics.offline = json_to_bool(raw).ok_or("not_a_bool")?,
        "lyrics_conversion" => {
            let text = raw.as_str().ok_or("not_a_string")?;
            config.lyrics.conversion = ConversionMode::parse(text).ok_or("unknown_value")?;
        }
        "lyrics_filter_credits" => {
            config.lyrics.text.filter_credits = json_to_bool(raw).ok_or("not_a_bool")?;
        }
        "lyrics_filter_placeholders" => {
            config.lyrics.text.filter_placeholders = json_to_bool(raw).ok_or("not_a_bool")?;
        }
        "lyrics_hide_kana" => {
            config.lyrics.text.hide_kana_annotations = json_to_bool(raw).ok_or("not_a_bool")?;
        }
        "lyrics_hide_brackets" => {
            config.lyrics.text.hide_bracket_annotations = json_to_bool(raw).ok_or("not_a_bool")?;
        }
        "lyrics_cache_no_lyrics" => {
            config.lyrics.cache_no_lyrics = json_to_bool(raw).ok_or("not_a_bool")?;
        }
        "lyrics_karaoke_enabled" => {
            config.lyrics.karaoke.enabled = json_to_bool(raw).ok_or("not_a_bool")?;
        }
        "lyrics_feather_percent" => {
            let requested = json_to_integral_int(raw).ok_or("not_an_integer")?;
            config.lyrics.karaoke.feather_percent = snap_lyrics_feather_percent(requested);
        }
        "lyrics_lit_color" => {
            let text = raw.as_str().ok_or("not_a_string")?;
            config.lyrics.karaoke.lit_color = LyricColorPreset::parse(text).ok_or("unknown_value")?;
        }
        "lyrics_rest_color" => {
            let text = raw.as_str().ok_or("not_a_string")?;
            config.lyrics.karaoke.rest_color = LyricColorPreset::parse(text).ok_or("unknown_value")?;
        }
        "lyrics_lit_opacity" => config.lyrics.karaoke.lit_opacity = parse_lyrics_opacity(raw)?,
        "lyrics_rest_opacity" => config.lyrics.karaoke.rest_opacity = parse_lyrics_opacity(raw)?,
        "lyrics_alignment" => {
            let text = raw.as_str().ok_or("not_a_string")?;
            config.lyrics.layout.alignment = LyricAlignment::parse(text).ok_or("unknown_value")?;
        }
        "lyrics_center_last_only" => {
            config.lyrics.layout.center_last_only = json_to_bool(raw).ok_or("not_a_bool")?;
        }
        "lyrics_animate_centering" => {
            config.lyrics.layout.animate_centering = json_to_bool(raw).ok_or("not_a_bool")?;
        }
        // ---- 歌词升级 v15（v2.8.0）：在线源 / 本地库 / 双语 / 重试预算 / v2 管线灰度 ----
        "lyrics_source_netease" => {
            let enabled = json_to_bool(raw).ok_or("not_a_bool")?;
            set_lyrics_source_enabled(config, LYRICS_SOURCE_NETEASE, enabled);
        }
        "lyrics_source_qq" => {
            let enabled = json_to_bool(raw).ok_or("not_a_bool")?;
            set_lyrics_source_enabled(config, LYRICS_SOURCE_QQ, enabled);
        }
        "lyrics_source_kugou" => {
            let enabled = json_to_bool(raw).ok_or("not_a_bool")?;
            set_lyrics_source_enabled(config, LYRICS_SOURCE_KUGOU, enabled);
        }
        "lyrics_source_soda" => {
            let enabled = json_to_bool(raw).ok_or("not_a_bool")?;
            set_lyrics_source_enabled(config, LYRICS_SOURCE_SODA, enabled);
        }
        "lyrics_prefer_word_by_word" => {
            config.lyrics.sources.prefer_word_by_word = json_to_bool(raw).ok_or("not_a_bool")?;
        }
        "lyrics_online_rule" => {
            let text = raw.as_str().ok_or("not_a_string")?;
            config.lyrics.sources.online_rule = parse_lyrics_online_rule(text).ok_or("unknown_value")?;
        }
        "lyrics_source_priority" => {
            let text = raw.as_str().ok_or("not_a_string")?;
            config.lyrics.sources.priority = parse_lyrics_source_priority(text);
        }
        "lyrics_pipeline_v2" => {
            config.lyrics.pipeline_v2 = json_to_bool(raw).ok_or("not_a_bool")?;
        }
        "lyrics_local_directories" => {
            let text = raw.as_str().ok_or("not_a_string")?;
            config.lyrics.local.directories = parse_lyrics_local_directories(text);
        }
        "lyrics_local_mode" => {
            let text = raw.as_str().ok_or("not_a_string")?;
            config.lyrics.local.mode = parse_lyrics_local_mode(text).ok_or("unknown_value")?;
        }
        "lyrics_bilingual_coexist" => {
            config.lyrics.bilingual.keep_translation_with_romanization = json_to_bool(raw).ok_or("not_a_bool")?;
        }
        "lyrics_retry_budget" => config.lyrics.retry_budget = parse_lyrics_retry_budget(raw)?,
        _ => return Err("unknown_key"),
    }
    Ok(())
}

// ---- 歌词升级 v15（v2.8.0）：来源 / 本地库 / 双语 / 重试预算 / v2 管线 -------------------------

/// 在线歌词源 ID 的唯一合法集合与稳定顺序（与 `meowody_core::config` 常量一致）。
/// 任何来源开关写回 `config.lyrics.sources.enabled` 时都按此顺序归一化。
const LYRICS_SOURCE_ORDER: [&str; 4] = [
    LYRICS_SOURCE_NETEASE,
    LYRICS_SOURCE_QQ,
    LYRICS_SOURCE_KUGOU,
    LYRICS_SOURCE_SODA,
];

/// 在线取词规则的合法线值（与 `LyricsOnlineRule` 的 serde `snake_case` 一一对应）。
const LYRICS_ONLINE_RULE_VALUES: [(&str, LyricsOnlineRule); 4] = [
    ("default", LyricsOnlineRule::Default),
    ("sequential", LyricsOnlineRule::Sequential),
    ("parallel_ordered", LyricsOnlineRule::ParallelOrdered),
    ("parallel_first_available", LyricsOnlineRule::ParallelFirstAvailable),
];

/// 本地歌词库模式的合法线值（与 `LyricsLocalMode` 的 serde `snake_case` 一一对应）。
const LYRICS_LOCAL_MODE_VALUES: [(&str, LyricsLocalMode); 3] = [
    ("disabled", LyricsLocalMode::Disabled),
    ("fallback_only", LyricsLocalMode::FallbackOnly),
    ("first", LyricsLocalMode::First),
];

/// `lyrics_retry_budget` 的合法上限：0 = 使用默认上限 10 次，1..=10 直接生效。
const LYRICS_RETRY_BUDGET_MAX: u8 = 10;

/// 读取 `config.lyrics.sources.enabled` 是否包含某个来源（大小写/首尾空白容错，与 core 规范化一致）。
fn lyrics_source_enabled(config: &meowody_core::Config, id: &str) -> bool {
    config
        .lyrics
        .sources
        .enabled
        .iter()
        .any(|item| item.trim().eq_ignore_ascii_case(id))
}

/// 归一化启用的在线源：只保留 [`LYRICS_SOURCE_ORDER`] 里的合法 ID、去重，并固定为
/// netease→qq→kugou→soda 的稳定顺序（未知/重复项被丢弃）。
fn normalize_lyrics_enabled_sources(enabled: &[String]) -> Vec<String> {
    LYRICS_SOURCE_ORDER
        .iter()
        .filter(|canonical| enabled.iter().any(|item| item.trim().eq_ignore_ascii_case(canonical)))
        .map(|canonical| (*canonical).to_owned())
        .collect()
}

/// 写入单个在线源开关：先增删再统一归一化（固定顺序 / 去重 / 丢弃未知 ID）。
fn set_lyrics_source_enabled(config: &mut meowody_core::Config, id: &str, enabled: bool) {
    let mut enabled_ids = config.lyrics.sources.enabled.clone();
    if enabled {
        if !enabled_ids.iter().any(|item| item.trim().eq_ignore_ascii_case(id)) {
            enabled_ids.push(id.to_owned());
        }
    } else {
        enabled_ids.retain(|item| !item.trim().eq_ignore_ascii_case(id));
    }
    config.lyrics.sources.enabled = normalize_lyrics_enabled_sources(&enabled_ids);
}

/// 解析 `lyrics_online_rule` 的线值：只接受 [`LYRICS_ONLINE_RULE_VALUES`]，未知值返回 `None`
/// （不夹取、不回落默认）。
fn parse_lyrics_online_rule(text: &str) -> Option<LyricsOnlineRule> {
    LYRICS_ONLINE_RULE_VALUES
        .iter()
        .find(|(wire, _)| *wire == text)
        .map(|(_, rule)| *rule)
}

/// `LyricsOnlineRule` → 页面/状态统一使用的线值。
fn lyrics_online_rule_str(rule: LyricsOnlineRule) -> &'static str {
    LYRICS_ONLINE_RULE_VALUES
        .iter()
        .find(|(_, candidate)| *candidate == rule)
        .map(|(wire, _)| *wire)
        .unwrap_or("default")
}

/// 解析 `lyrics_local_mode` 的线值：只接受 [`LYRICS_LOCAL_MODE_VALUES`]，未知值返回 `None`。
fn parse_lyrics_local_mode(text: &str) -> Option<LyricsLocalMode> {
    LYRICS_LOCAL_MODE_VALUES
        .iter()
        .find(|(wire, _)| *wire == text)
        .map(|(_, mode)| *mode)
}

/// `LyricsLocalMode` → 页面/状态统一使用的线值。
fn lyrics_local_mode_str(mode: LyricsLocalMode) -> &'static str {
    LYRICS_LOCAL_MODE_VALUES
        .iter()
        .find(|(_, candidate)| *candidate == mode)
        .map(|(wire, _)| *wire)
        .unwrap_or("fallback_only")
}

/// 解析 `lyrics_source_priority` 文本：按逗号拆分，trim + 小写，只保留合法来源 ID，
/// 去重（保留首次出现顺序）；空串 → 空列表（清空优先级，回到默认注册顺序）。
fn parse_lyrics_source_priority(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in text.split(',') {
        let id = part.trim().to_ascii_lowercase();
        if id.is_empty() || !LYRICS_SOURCE_ORDER.contains(&id.as_str()) || out.iter().any(|seen| seen == &id) {
            continue;
        }
        out.push(id);
    }
    out
}

/// 优先级列表 → 页面文本：先按 [`parse_lyrics_source_priority`] 同规则归一化，再用逗号连接。
/// 保证「回读文本再写回」得到同一份 `Vec<String>`（非法/重复项在回读时也不会丢）。
fn format_lyrics_source_priority(priority: &[String]) -> String {
    parse_lyrics_source_priority(&priority.join(",")).join(",")
}

/// 解析 `lyrics_local_directories` 文本：按换行（`\n` / `\r`）或分号 `;` 拆分为目录列表，
/// trim、去空项、去重（保留首次出现顺序）。**不校验目录是否存在**，原样保存用户写的路径。
fn parse_lyrics_local_directories(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in text.split(['\n', '\r', ';']) {
        let dir = part.trim();
        if dir.is_empty() || out.iter().any(|seen| seen == dir) {
            continue;
        }
        out.push(dir.to_owned());
    }
    out
}

/// 本地目录列表 → 页面文本（每行一个目录）：先按 [`parse_lyrics_local_directories`] 同规则归一化，
/// 再用 `\n` 连接。保证回读文本（textarea 每行一个）再写回得到同一份 `Vec<String>`。
fn format_lyrics_local_directories(directories: &[String]) -> String {
    parse_lyrics_local_directories(&directories.join("\n")).join("\n")
}

/// 解析 `lyrics_retry_budget`：只接受整数（[`json_to_integral_int`]），
/// 非整数 → `not_an_integer`；整数但不在 `0..=10` → `not_a_level`（**不夹取**，与同页
/// `lyrics_lit_opacity` / `lyrics_rest_opacity` 的越界拒绝风格一致）。
fn parse_lyrics_retry_budget(raw: &serde_json::Value) -> Result<u8, &'static str> {
    let requested = json_to_integral_int(raw).ok_or("not_an_integer")?;
    if (0..=i64::from(LYRICS_RETRY_BUDGET_MAX)).contains(&requested) {
        Ok(requested as u8)
    } else {
        Err("not_a_level")
    }
}

/// 歌词页复位时涉及的字段快照（`enabled` / `offline` / `conversion` / `text` / `karaoke` /
/// `layout` / `cache_no_lyrics` / `motion` / `sources` / `local.mode` / `bilingual` /
/// `retry_budget` / `pipeline_v2`）；`spacing` / `hover_time` 与 `local.directories`
/// （用户手工维护的本地歌词目录数据）不在此列，复位时保持不动。
///
/// v2.1 B3 §5.3：`lyrics.motion`（换行淡入淡出 `transition_enabled` 与动画时长 `duration`）
/// 的控件搬到歌词页「显示与动效」后，从布局页 reset 范围移到歌词页 reset 范围。
type LyricsPageFields = (
    bool,
    bool,
    ConversionMode,
    LyricsTextConfig,
    LyricsKaraokeConfig,
    LyricsLayoutConfig,
    bool,
    LyricsMotionConfig,
    LyricsSourcesConfig,
    LyricsLocalMode,
    LyricsBilingualConfig,
    // 标准库只为元组实现到 12 元 PartialEq；把 (retry_budget, pipeline_v2) 合并为一元。
    (u8, bool),
);

/// 取歌词页字段快照（供 [`reset_lyrics_page`] 判断是否真的发生了变化）。
fn lyrics_page_fields(lyrics: &LyricsConfig) -> LyricsPageFields {
    (
        lyrics.enabled,
        lyrics.offline,
        lyrics.conversion,
        lyrics.text.clone(),
        lyrics.karaoke,
        lyrics.layout,
        lyrics.cache_no_lyrics,
        lyrics.motion,
        lyrics.sources.clone(),
        lyrics.local.mode,
        lyrics.bilingual.clone(),
        (lyrics.retry_budget, lyrics.pipeline_v2),
    )
}

/// 批次 8（v2.1 B3 调整）：歌词页「恢复默认」的纯函数复位层（可单测）：只复位歌词页字段。
///
/// 复位 `enabled` / `offline` / `conversion` / `text` / `karaoke` / `layout` / `cache_no_lyrics`
/// / `motion` → `LyricsConfig::default()` 的值；v15 起还复位 `sources`（开关 / 优先级 / 在线规则 /
/// 逐字优先）、`local.mode`、`bilingual`、`retry_budget` 与 `pipeline_v2`。
///
/// **不动** `spacing`（布局页）与 `hover_time`（外观页）；**也不清空 `local.directories`**——
/// 本地歌词目录是用户手工选择的目录数据，不随「重置歌词页」这类显示设置复位而被误删。
/// 也不动其它任何配置。返回是否真的有字段变化。
fn reset_lyrics_page(config: &mut meowody_core::Config) -> bool {
    let defaults = LyricsConfig::default();
    let before = lyrics_page_fields(&config.lyrics);
    config.lyrics.enabled = defaults.enabled;
    config.lyrics.offline = defaults.offline;
    config.lyrics.conversion = defaults.conversion;
    config.lyrics.text = defaults.text;
    config.lyrics.karaoke = defaults.karaoke;
    config.lyrics.layout = defaults.layout;
    config.lyrics.cache_no_lyrics = defaults.cache_no_lyrics;
    config.lyrics.motion = defaults.motion;
    config.lyrics.sources = defaults.sources;
    // 本地库模式复位默认；`local.directories` 保留用户数据（见函数文档）。
    config.lyrics.local.mode = defaults.local.mode;
    config.lyrics.bilingual = defaults.bilingual;
    config.lyrics.retry_budget = defaults.retry_budget;
    config.lyrics.pipeline_v2 = defaults.pipeline_v2;
    before != lyrics_page_fields(&config.lyrics)
}

// ---- 批次 9：布局 / 背景 / 快捷键 / 诊断（state / set / reset 纯函数层）------------------------

fn apply_layout_set(config: &mut meowody_core::Config, key: &str, raw: &serde_json::Value) -> Result<(), &'static str> {
    match key {
        "layout_font_epx" => {
            let v = json_to_integral_int(raw)
                .ok_or("not_an_integer")?
                .clamp(i64::from(LYRIC_CUR_EPX_MIN), i64::from(LYRIC_CUR_EPX_MAX));
            config.lyric_cur_epx = v as u8;
        }
        "layout_spacing_preset" => {
            let text = raw.as_str().ok_or("not_a_string")?;
            config.lyrics.spacing.preset = LyricSpacingPreset::parse(text).ok_or("unknown_value")?;
        }
        "layout_cover_spectrum_gap" => {
            config.lyrics.spacing.cover_spectrum_gap_epx =
                clamp_i64_to_u8(json_to_integral_int(raw).ok_or("not_an_integer")?, 0, 12);
        }
        "layout_spectrum_lyrics_gap" => {
            config.lyrics.spacing.spectrum_lyrics_gap_epx =
                clamp_i64_to_u8(json_to_integral_int(raw).ok_or("not_an_integer")?, 0, 12);
        }
        "layout_box_width" => {
            let raw_width = json_to_integral_int(raw).ok_or("not_an_integer")?;
            config.lyrics.spacing.lyric_box_width_epx = if raw_width == 0 {
                0
            } else {
                let clamped = raw_width.clamp(i64::from(LYRIC_BOX_WIDTH_MIN_EPX), i64::from(LYRIC_BOX_WIDTH_MAX_EPX));
                let snapped =
                    LYRIC_BOX_WIDTH_MIN_EPX as i64 + ((clamped - LYRIC_BOX_WIDTH_MIN_EPX as i64 + 8) / 16) * 16;
                snapped.min(LYRIC_BOX_WIDTH_MAX_EPX as i64) as u16
            };
        }
        "layout_next_line_offset" => {
            config.lyrics.spacing.next_line_offset_epx =
                clamp_i64_to_u8(json_to_integral_int(raw).ok_or("not_an_integer")?, 0, 8);
        }
        "layout_cover_margin" => {
            config.lyrics.spacing.cover_margin_epx =
                clamp_i64_to_u8(json_to_integral_int(raw).ok_or("not_an_integer")?, 0, 6);
        }
        "layout_edge_fade" => {
            config.lyrics.spacing.lyric_edge_fade_epx =
                clamp_i64_to_u8(json_to_integral_int(raw).ok_or("not_an_integer")?, 0, 64);
        }
        "layout_transition_enabled" => {
            config.lyrics.motion.transition_enabled = json_to_bool(raw).ok_or("not_a_bool")?;
        }
        "layout_motion_duration" => {
            let text = raw.as_str().ok_or("not_a_string")?;
            config.lyrics.motion.duration = LyricMotionDuration::parse(text).ok_or("unknown_value")?;
        }
        _ => return Err("unknown_key"),
    }
    config.lyrics.spacing.clamp();
    Ok(())
}

fn clamp_i64_to_u8(value: i64, min: i64, max: i64) -> u8 {
    value.clamp(min, max) as u8
}

fn reset_layout_page(config: &mut meowody_core::Config) -> bool {
    // v2.1 B3 §5.3：`lyrics.motion` 已归歌词页 reset 范围；布局页只复位字号与间距。
    let before = (config.lyric_cur_epx, config.lyrics.spacing);
    config.lyric_cur_epx = meowody_core::config::LYRIC_CUR_EPX_DEFAULT;
    config.lyrics.spacing = LyricsSpacingConfig::default();
    before != (config.lyric_cur_epx, config.lyrics.spacing)
}

fn apply_background_set(
    config: &mut meowody_core::Config,
    key: &str,
    raw: &serde_json::Value,
) -> Result<(), &'static str> {
    match key {
        "background_base_layer" => config.background.base_layer = json_to_bool(raw).ok_or("not_a_bool")?,
        "background_cover_texture" => config.background.cover_texture = json_to_bool(raw).ok_or("not_a_bool")?,
        "background_texture_opacity" => {
            config.background.texture_opacity =
                clamp_i64_to_u8(json_to_integral_int(raw).ok_or("not_an_integer")?, 0, 100);
        }
        "background_strength" => {
            config.background.strength = clamp_i64_to_u8(json_to_integral_int(raw).ok_or("not_an_integer")?, 0, 100);
        }
        "background_style" => {
            let text = raw.as_str().ok_or("not_a_string")?;
            let style = BackgroundStyle::parse(text)
                .filter(|s| s.is_valid())
                .ok_or("unknown_value")?;
            config.background.style = style;
        }
        _ => return Err("unknown_key"),
    }
    config.background.clamp();
    Ok(())
}

fn reset_background_page(config: &mut meowody_core::Config) -> bool {
    let before = config.background;
    let hint = config.background.coexist_hint_shown;
    config.background = BackgroundConfig::default();
    config.background.coexist_hint_shown = hint;
    before != config.background
}

fn apply_hotkeys_set(
    config: &mut meowody_core::Config,
    key: &str,
    raw: &serde_json::Value,
) -> Result<(), &'static str> {
    match key {
        "hotkeys_enabled" => config.hotkeys.enabled = json_to_bool(raw).ok_or("not_a_bool")?,
        _ => return Err("unknown_key"),
    }
    Ok(())
}

fn reset_hotkeys_page(config: &mut meowody_core::Config) -> bool {
    let before = config.hotkeys.enabled;
    config.hotkeys.enabled = HotkeysConfig::default().enabled;
    before != config.hotkeys.enabled
}

fn apply_diagnostics_set(
    config: &mut meowody_core::Config,
    key: &str,
    raw: &serde_json::Value,
) -> Result<(), &'static str> {
    match key {
        "diagnostics_enabled" => config.diagnostics.enabled = json_to_bool(raw).ok_or("not_a_bool")?,
        "diagnostics_to_log" => config.diagnostics.to_log = json_to_bool(raw).ok_or("not_a_bool")?,
        _ => return Err("unknown_key"),
    }
    Ok(())
}

fn reset_diagnostics_page(config: &mut meowody_core::Config) -> bool {
    let before = config.diagnostics;
    config.diagnostics = DiagnosticsConfig::default();
    before != config.diagnostics
}

/// 单个播放来源标识的最大长度（归一化后）。
const MEDIA_SOURCE_MAX_LEN: usize = 128;
/// 白名单最多允许的来源条目数。
const MEDIA_SOURCE_MAX_ENTRIES: usize = 128;

/// 与媒体层一致的来源标识归一化：trim + ASCII 小写 + 去 `.exe` 后缀。
fn normalize_media_source(value: &str) -> String {
    let normalized = value.trim().to_ascii_lowercase();
    normalized
        .strip_suffix(".exe")
        .filter(|stem| !stem.is_empty())
        .unwrap_or(&normalized)
        .to_owned()
}

fn checked_media_source(value: &str) -> Result<String, &'static str> {
    let normalized = normalize_media_source(value);
    if normalized.len() > MEDIA_SOURCE_MAX_LEN {
        return Err("source_too_long");
    }
    Ok(normalized)
}

/// S6：WebView「播放来源」页的配置写入（校验后写配置副本，失败不改真实配置）。
fn apply_media_sources_set(
    config: &mut meowody_core::Config,
    key: &str,
    raw: &serde_json::Value,
) -> Result<(), &'static str> {
    match key {
        "media_sources_selection" => {
            let text = raw.as_str().ok_or("not_a_string")?;
            let sources = &mut config.media_sources;
            sources.selection = match text {
                "automatic" => SourceSelectionMode::Automatic,
                "latest" => SourceSelectionMode::LatestSession,
                "preferred" => {
                    let existing = match &sources.selection {
                        SourceSelectionMode::PreferredApplication { source_id } => checked_media_source(source_id)?,
                        _ => String::new(),
                    };
                    SourceSelectionMode::PreferredApplication { source_id: existing }
                }
                _ => return Err("unknown_value"),
            };
            // 明确切换选择模式（即使点的是当前模式）都回到自动策略，清除手选。
            sources.manual_source = None;
        }
        "media_sources_preferred_source" => {
            let text = raw.as_str().ok_or("not_a_string")?;
            let normalized = checked_media_source(text)?;
            if normalized.is_empty() {
                if matches!(
                    config.media_sources.selection,
                    SourceSelectionMode::PreferredApplication { .. }
                ) {
                    config.media_sources.selection = SourceSelectionMode::Automatic;
                    config.media_sources.manual_source = None;
                }
            } else {
                config.media_sources.selection = SourceSelectionMode::PreferredApplication { source_id: normalized };
                config.media_sources.manual_source = None;
            }
        }
        "media_sources_whitelist_enabled" => {
            config.media_sources.whitelist_enabled = json_to_bool(raw).ok_or("not_a_bool")?;
        }
        "media_sources_allowed_sources" => {
            let entries = raw.as_array().ok_or("not_an_array")?;
            if entries.len() > MEDIA_SOURCE_MAX_ENTRIES {
                return Err("too_many_sources");
            }
            let mut normalized = Vec::new();
            for entry in entries {
                let text = entry.as_str().ok_or("not_a_string")?;
                let source = checked_media_source(text)?;
                if !source.is_empty() {
                    normalized.push(source);
                }
            }
            normalized.sort();
            normalized.dedup();
            config.media_sources.allowed_sources = normalized;
        }
        "media_sources_manual_source" => {
            let text = raw.as_str().ok_or("not_a_string")?;
            let normalized = checked_media_source(text)?;
            config.media_sources.manual_source = (!normalized.is_empty()).then_some(normalized);
        }
        _ => return Err("unknown_key"),
    }
    Ok(())
}

fn reset_media_sources_page(config: &mut meowody_core::Config) -> bool {
    let before = config.media_sources.clone();
    config.media_sources = MediaSourcesConfig::default();
    before != config.media_sources
}

fn parse_diagnostic_action(value: &serde_json::Value) -> Result<SettingsAction, &'static str> {
    let action = value.get("action").and_then(|v| v.as_str()).ok_or("not_a_string")?;
    match action {
        "export" => Ok(SettingsAction::ExportDiagnostics),
        "open_logs" => Ok(SettingsAction::OpenLogFolder),
        "about" => Ok(SettingsAction::ShowAbout),
        _ => Err("unknown_value"),
    }
}

// ============================================================================
// 创建辅助
// ============================================================================

/// 等待结果：回调值 / 超时 / 收到 WM_QUIT / 回调通道断开。
enum WaitOutcome<T> {
    Value(T),
    Timeout,
    Quit,
    Disconnected,
}

/// 在 UI 线程上等待一个 COM 异步回调的结果，同时保持消息泵运转。
///
/// 只派发**当前线程**的消息；`hwnd == NULL` 的线程消息（`WM_HOTKEY` 等）原样重投回队列，
/// `WM_QUIT` 则 `PostQuitMessage` 后立刻返回 `Quit`，保证宿主主循环语义不丢。
fn wait_for_result<T>(receiver: &Receiver<T>, timeout: Duration) -> WaitOutcome<T> {
    let deadline = Instant::now() + timeout;
    let mut msg = MSG::default();
    loop {
        match receiver.try_recv() {
            Ok(value) => return WaitOutcome::Value(value),
            Err(TryRecvError::Disconnected) => return WaitOutcome::Disconnected,
            Err(TryRecvError::Empty) => {}
        }
        if Instant::now() >= deadline {
            return WaitOutcome::Timeout;
        }
        // 清空当前已入队的消息（一次 Peek/Dispatch 一批，避免逐条 sleep）。
        loop {
            let has_message = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) };
            if !has_message.as_bool() {
                break;
            }
            match receiver.try_recv() {
                Ok(value) => return WaitOutcome::Value(value),
                Err(TryRecvError::Disconnected) => return WaitOutcome::Disconnected,
                Err(TryRecvError::Empty) => {}
            }
            if msg.hwnd.0.is_null() {
                // 线程消息：不属于任何窗口。WM_QUIT 交还宿主；其它（WM_HOTKEY 等）原样放回队列。
                if msg.message == WM_QUIT {
                    let code = msg.wParam.0 as i32;
                    tracing::info!("web_settings wait_aborted reason=wm_quit");
                    unsafe { PostQuitMessage(code) };
                    return WaitOutcome::Quit;
                }
                let _ = unsafe { PostMessageW(None, msg.message, msg.wParam, msg.lParam) };
                continue;
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        // 没有可派发消息：等到有输入到达或很短的时间片结束（再查一次回调）。
        let remaining = deadline.saturating_duration_since(Instant::now());
        let slice_ms = remaining.as_millis().clamp(1, 30) as u32;
        unsafe {
            let _ = MsgWaitForMultipleObjects(None, false, slice_ms, QS_ALLINPUT);
        }
    }
}

/// 创建 WebView2 环境（用户数据目录 + 可选 `--remote-debugging-port`）。
fn create_environment(
    user_data_dir: &Path,
    debug_port: Option<&str>,
    started: Instant,
) -> Result<wv2::ICoreWebView2Environment, String> {
    let browser_args = build_browser_args(debug_port);
    if let Some(port) = debug_port {
        tracing::info!("web_settings debug_port_enabled port={port}");
    }
    tracing::info!("web_settings browser_args args={browser_args:?}");
    let options = CoreWebView2EnvironmentOptions::default();
    // SAFETY: options 是刚创建的本地对象，未跨线程；setter 只写入字符串字段。
    // 参数恒非空：至少包含 `--disable-features=CalculateNativeWinOcclusion`（见常量文档）。
    unsafe { options.set_additional_browser_arguments(browser_args.clone()) };
    let options: wv2::ICoreWebView2EnvironmentOptions = options.into();

    let (sender, receiver) = mpsc::channel::<Result<wv2::ICoreWebView2Environment, String>>();
    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |error_code, environment| {
        // 回调的 `error_code` 是 `windows::core::Result<(), Error>`（webview2-com 0.38 的契约）。
        let result = match environment {
            Some(environment) if error_code.is_ok() => Ok(environment),
            Some(_) => Err(format!("WebView2 环境回调失败：{error_code:?}")),
            None if error_code.is_ok() => Err("环境创建完成但未返回 ICoreWebView2Environment".to_string()),
            None => Err(format!("WebView2 环境回调失败：{error_code:?}")),
        };
        let _ = sender.send(result);
        Ok(())
    }));

    let user_data_w = wide(&user_data_dir.to_string_lossy());
    if let Err(error) = unsafe {
        wv2::CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR61::null(),
            PCWSTR61(user_data_w.as_ptr()),
            &options,
            &handler,
        )
    } {
        return Err(format!("CreateCoreWebView2EnvironmentWithOptions 调用失败：{error}"));
    }

    match wait_for_result(&receiver, CREATE_WAIT_TIMEOUT) {
        WaitOutcome::Value(Ok(environment)) => {
            tracing::info!(
                "web_settings environment_ready env_ms={}",
                started.elapsed().as_millis()
            );
            Ok(environment)
        }
        WaitOutcome::Value(Err(message)) => Err(format!("WebView2 环境创建失败：{message}")),
        WaitOutcome::Timeout => Err(format!(
            "等待 WebView2 环境创建回调超时（{} s）",
            CREATE_WAIT_TIMEOUT.as_secs()
        )),
        WaitOutcome::Quit => Err("等待 WebView2 环境创建时收到 WM_QUIT".to_string()),
        WaitOutcome::Disconnected => Err("WebView2 环境创建回调通道断开".to_string()),
    }
}

/// 在已创建（已显示）的窗口上创建 WebView2 控制器（带内部消息泵等待异步回调）。
fn create_controller(
    environment: &wv2::ICoreWebView2Environment,
    hwnd: HWND,
    started: Instant,
) -> Result<wv2::ICoreWebView2Controller, String> {
    let (sender, receiver) = mpsc::channel::<Result<wv2::ICoreWebView2Controller, String>>();
    let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |error_code, controller| {
        let result = match controller {
            Some(controller) if error_code.is_ok() => Ok(controller),
            Some(_) => Err(format!("WebView2 控制器回调失败：{error_code:?}")),
            None if error_code.is_ok() => Err("控制器创建完成但未返回 ICoreWebView2Controller".to_string()),
            None => Err(format!("WebView2 控制器回调失败：{error_code:?}")),
        };
        let _ = sender.send(result);
        Ok(())
    }));

    let parent = windows061::Win32::Foundation::HWND(hwnd.0);
    if let Err(error) = unsafe { environment.CreateCoreWebView2Controller(parent, &handler) } {
        return Err(format!("CreateCoreWebView2Controller 调用失败：{error}"));
    }

    match wait_for_result(&receiver, CREATE_WAIT_TIMEOUT) {
        WaitOutcome::Value(Ok(controller)) => {
            tracing::info!(
                "web_settings controller_ready controller_ms={}",
                started.elapsed().as_millis()
            );
            Ok(controller)
        }
        WaitOutcome::Value(Err(message)) => Err(format!("WebView2 控制器创建失败：{message}")),
        WaitOutcome::Timeout => Err(format!(
            "等待 WebView2 控制器创建回调超时（{} s）",
            CREATE_WAIT_TIMEOUT.as_secs()
        )),
        WaitOutcome::Quit => Err("等待 WebView2 控制器创建时收到 WM_QUIT".to_string()),
        WaitOutcome::Disconnected => Err("WebView2 控制器创建回调通道断开".to_string()),
    }
}

// ============================================================================
// 小工具
// ============================================================================

fn force_missing() -> bool {
    std::env::var(ENV_FORCE_MISSING)
        .map(|value| value.trim() == "1")
        .unwrap_or(false)
}

/// 读取 `MEOWODY_WEBVIEW_DEBUG_PORT`；仅接受 1–65535 的端口号，非法值忽略并记日志。
fn debug_port_env() -> Option<String> {
    let raw = std::env::var(ENV_DEBUG_PORT).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.parse::<u16>() {
        Ok(port) if port > 0 => Some(port.to_string()),
        _ => {
            tracing::warn!("web_settings debug_port_ignored value={trimmed:?}");
            None
        }
    }
}

/// 组装 `AdditionalBrowserArguments`：恒加防遮挡停摆参数，给了调试端口则合并（不覆盖）。
fn build_browser_args(debug_port: Option<&str>) -> String {
    let mut args = String::from(BROWSER_ARG_DISABLE_OCCLUSION);
    if let Some(port) = debug_port {
        args.push(' ');
        args.push_str("--remote-debugging-port=");
        args.push_str(port);
    }
    // 诊断扩展（默认不设置）：仅供排障 / 实验，例如 `--enable-logging --v=1 --log-file=...`。
    if let Ok(extra) = std::env::var("MEOWODY_WEBVIEW_EXTRA_ARGS") {
        let extra = extra.trim();
        if !extra.is_empty() {
            args.push(' ');
            args.push_str(extra);
        }
    }
    args
}

/// 用户数据目录：`%LOCALAPPDATA%\Meowody\webview2`（缺失时退回临时目录）。
fn user_data_dir() -> PathBuf {
    resolve_user_data_dir(
        std::env::var_os("MEOWODY_WEBVIEW_USER_DATA_DIR"),
        std::env::var_os("LOCALAPPDATA"),
        &std::env::temp_dir(),
    )
}

fn resolve_user_data_dir(
    override_dir: Option<std::ffi::OsString>,
    local_app_data: Option<std::ffi::OsString>,
    temp_dir: &Path,
) -> PathBuf {
    if let Some(dir) = override_dir.filter(|value| !value.is_empty()) {
        return PathBuf::from(dir);
    }
    let base = local_app_data
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| temp_dir.to_path_buf());
    base.join("Meowody").join("webview2")
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn scaled(epx: i32, dpi: u32) -> i32 {
    px_from_epx(epx, dpi_or_base(dpi))
}

/// 把 UI 线程初始化为 COM STA。`S_OK`（首次）与 `S_FALSE`（已是 STA）都算成功。
fn init_sta() -> Result<(), WebSettingsError> {
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    if hr.is_ok() {
        tracing::info!("web_settings com_sta ready hresult=0x{:08X}", hr.0 as u32);
        Ok(())
    } else {
        tracing::error!("web_settings com_sta_failed hresult=0x{:08X}", hr.0 as u32);
        Err(WebSettingsError::Create(format!(
            "无法把 UI 线程初始化为 COM STA（CoInitializeEx 失败，HRESULT=0x{:08X}）；WebView2 需要 STA",
            hr.0 as u32
        )))
    }
}

/// 注册窗口类（重复注册按已存在处理；`CreateWindowExW` 会给出真实错误）。
///
/// 背景刷用主题底色而不是系统 `COLOR_WINDOW`：窗口在 WebView2 控制器就绪前就已显示，
/// 这段时间由 `DefWindowProcW` 用该类背景刷擦除，看到的是与页面一致的深/浅底色，不会白闪。
///
/// P1-19：原先每次 `show()` 都无条件 `CreateSolidBrush`，但类注册只成功一次，
/// 之后 `RegisterClassW` 失败（ERROR_CLASS_ALREADY_EXISTS），新画刷从不
/// `DeleteObject` —— 每次打开设置窗口泄漏一个 GDI 画刷。
/// 现在类只注册一次（`REGISTERED` 守门），注册失败时立刻释放画刷；
/// 每次窗口创建后由 [`apply_class_background`] 用 `SetClassLongPtrW` 把类背景刷
/// 同步到当前主题（旧刷同时释放），主题变化因此对后续每个新窗口都生效。
fn register_class(hinstance: HINSTANCE, theme_dark: bool) {
    static REGISTERED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if REGISTERED.get().is_some() {
        return;
    }
    let _ = theme_dark;
    let class_name = wide(WINDOW_CLASS);
    let wc = WNDCLASSW {
        style: Default::default(),
        lpfnWndProc: Some(web_settings_wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: Default::default(),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
        // v2.3.5：类背景刷由 `apply_class_background` 在每次建窗后按档位设置：
        // 原生亚克力档为空刷（DWM backdrop 透出），不透明 / 旧回退档为主题实色。
        hbrBackground: HBRUSH::default(),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: PCWSTR(class_name.as_ptr()),
    };
    let atom = unsafe { RegisterClassW(&wc) };
    if atom != 0 {
        let _ = REGISTERED.set(());
        // 类已接管这支画刷（由后续 apply_class_background 或在进程退出时回收）。
        return;
    }
    let error = std::io::Error::last_os_error();
    tracing::debug!("web_settings register_class atom=0 error={error}");
    // 注册失败：本函数不再创建画刷，无需释放（P1-19 的泄漏路径已由空刷消除）。
}

/// 窗口类背景刷的颜色（深/浅主题底色，见 `THEME_*_RGB`）。
fn theme_color(theme_dark: bool) -> COLORREF {
    let (r, g, b) = if theme_dark { THEME_DARK_RGB } else { THEME_LIGHT_RGB };
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

fn apply_class_background(hwnd: HWND, theme_dark: bool, solid: bool) {
    // 透底路线（合成底板 / Accent）用空刷：窗口不被 GDI 刷成实色，桌面从透明处透出；
    // 不透明档 / Solid 路线用主题实色刷。
    let brush = if solid {
        unsafe { CreateSolidBrush(theme_color(theme_dark)) }
    } else {
        HBRUSH::default()
    };
    let old = unsafe { SetClassLongPtrW(hwnd, GCLP_HBRBACKGROUND, brush.0 as isize) };
    if old != 0 && old != brush.0 as usize {
        let _ = unsafe { DeleteObject(HGDIOBJ(old as *mut core::ffi::c_void)) };
    }
}

/// v2.4.0 真透明：不透明档或 Solid 路线时，窗口类背景刷 / 控制器默认背景用主题实色。
fn backdrop_solid(mode: SettingsBackdrop, backdrop: &Backdrop) -> bool {
    mode == SettingsBackdrop::Opaque || !backdrop.is_translucent()
}

/// v2.4.0 真透明：按 路线 A（Windows.UI.Composition 合成底板）→ 路线 B（Accent）→ 实色
/// 的顺序挂底图。每一级降级都写日志（`backdrop_fallback`）；实际路线写入 `BACKDROP_ROUTE`
/// （`state.backdrop_route`，页面据此在顶部明示降级）。
fn attach_backdrop(hwnd: HWND, mode: SettingsBackdrop, theme_dark: bool) -> Backdrop {
    // 验收演练钩子（不面向用户、不写配置）：`MEOWODY_BACKDROP_FORCE=accent` 强制跳过路线 A，
    // `=solid` 强制全降级到实色，用来实拍验证"路线 A 失败→路线 B"与"全部失败→实色+页面明示"。
    let force = std::env::var("MEOWODY_BACKDROP_FORCE").unwrap_or_default();
    let skip_composition = force.eq_ignore_ascii_case("accent");
    if force.eq_ignore_ascii_case("solid") {
        tracing::warn!(
            "web_settings backdrop_fallback reason=forced_solid mode={}",
            mode.as_str()
        );
        set_backdrop_route_static("solid");
        return Backdrop::Solid;
    }
    if skip_composition {
        tracing::warn!(
            "web_settings backdrop_fallback reason=forced_accent mode={}",
            mode.as_str()
        );
    }
    let build = os_build_number().unwrap_or(0);
    if !skip_composition && build >= MIN_COMPOSITION_BACKDROP_BUILD {
        match crate::composition::CompositionBackdrop::attach(hwnd, mode, theme_dark) {
            Ok(layer) => {
                tracing::info!(
                    "web_settings backdrop_attached route=composition mode={}",
                    mode.as_str()
                );
                set_backdrop_route_static("composition");
                return Backdrop::Composition(layer);
            }
            Err(reason) => {
                tracing::warn!(
                    "web_settings backdrop_fallback reason=composition_failed detail={reason} mode={}",
                    mode.as_str()
                );
            }
        }
    } else if !skip_composition {
        tracing::info!(
            "web_settings backdrop_fallback reason=windows_build build={build} mode={}",
            mode.as_str()
        );
    }
    if mode == SettingsBackdrop::Glass && build >= MIN_COMPOSITION_BACKDROP_BUILD {
        tracing::warn!("web_settings backdrop_fallback reason=accent_glass_unsupported build={build} mode=glass");
    }
    if mode != SettingsBackdrop::Opaque && crate::composition::apply_accent(hwnd, mode, theme_dark) {
        tracing::info!("web_settings backdrop_attached route=accent mode={}", mode.as_str());
        set_backdrop_route_static("accent");
        return Backdrop::Accent;
    }
    tracing::info!("web_settings backdrop_attached route=solid mode={}", mode.as_str());
    set_backdrop_route_static("solid");
    Backdrop::Solid
}

/// 批次 3：把设置里的 `ThemeMode` 折算成实际深浅色（`Auto` 跟随系统）。
fn effective_theme_dark(mode: ThemeMode) -> bool {
    match mode {
        ThemeMode::Dark => true,
        ThemeMode::Light => false,
        ThemeMode::Auto => crate::system::is_dark_theme(),
    }
}

/// 批次 3：给无边框窗设置 DWM 圆角 / 深色属性 / 边框色（Win11 生效；Win10 失败只记 debug）。
fn apply_window_theme(hwnd: HWND, theme_dark: bool) {
    let round = DWMWCP_ROUND;
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &round as *const _ as *const c_void,
            std::mem::size_of::<i32>() as u32,
        )
    };
    let dark: i32 = if theme_dark { 1 } else { 0 };
    if let Err(e) = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const i32 as *const c_void,
            std::mem::size_of::<i32>() as u32,
        )
    } {
        tracing::debug!("web_settings dwm_dark_mode_failed error={e}");
    }
    let (r, g, b) = if theme_dark { THEME_DARK_RGB } else { THEME_LIGHT_RGB };
    let border = COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16));
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &border as *const COLORREF as *const c_void,
            std::mem::size_of::<COLORREF>() as u32,
        )
    };
}

/// 批次 3 / v2.4.0：WebView2 控制器的默认背景色。
/// `solid = true`（不透明档 / Solid 路线）：主题实色，页面绘制前也不露白底；
/// `solid = false`（玻璃 / 磨砂的透底路线）：A=0 全透明，页面透明处透出合成底板 / Accent。
fn apply_controller_background(controller: Option<&wv2::ICoreWebView2Controller>, theme_dark: bool, solid: bool) {
    let Some(controller) = controller else {
        return;
    };
    let (r, g, b) = if theme_dark { THEME_DARK_RGB } else { THEME_LIGHT_RGB };
    let color = if solid {
        wv2::COREWEBVIEW2_COLOR {
            A: 0xFF,
            R: r,
            G: g,
            B: b,
        }
    } else {
        wv2::COREWEBVIEW2_COLOR { A: 0, R: 0, G: 0, B: 0 }
    };
    // `SetDefaultBackgroundColor` 定义在 `ICoreWebView2Controller2`（Controller 的扩展接口）上。
    match controller.cast::<wv2::ICoreWebView2Controller2>() {
        Ok(controller2) => {
            if let Err(e) = unsafe { controller2.SetDefaultBackgroundColor(color) } {
                tracing::warn!("web_settings set_background_color_failed error={e}");
            }
        }
        Err(e) => tracing::warn!("web_settings controller2_unavailable error={e}"),
    }
}

/// 以主显示器工作区为中心计算外框矩形（尺寸按主 DPI 缩放，超出工作区时钳到工作区）。
fn centered_outer_rect(design_w: i32, design_h: i32, dpi: u32) -> (i32, i32, i32, i32) {
    let mut work = RECT::default();
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut RECT as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok();
    if !ok || work.right <= work.left || work.bottom <= work.top {
        work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        tracing::warn!("web_settings work_area_fallback rect=0,0,1920,1080");
    }
    let work_w = work.right - work.left;
    let work_h = work.bottom - work.top;
    let w = scaled(design_w, dpi).min(work_w);
    // v2.1 §5.1：初始高度夹到 min(目标高, 工作区高 − 32px)。
    let h = scaled(design_h, dpi).min((work_h - 32).max(1));
    let x = work.left + (work_w - w) / 2;
    let y = work.top + (work_h - h) / 2;
    (x, y, w, h)
}

fn is_live_hwnd(hwnd: HWND) -> bool {
    !hwnd.0.is_null() && unsafe { IsWindow(Some(hwnd)).as_bool() }
}

unsafe fn state_ptr(hwnd: HWND) -> *mut WindowState {
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowState }
}

/// 窗口仍存活且 `GWLP_USERDATA` 仍指向本 state（初始化期间窗口被关掉则 state 已释放）。
fn window_alive_with_state(hwnd: HWND, expected: *mut WindowState) -> bool {
    if !is_live_hwnd(hwnd) {
        return false;
    }
    let current = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowState;
    current == expected
}

fn show_window(hwnd: HWND) {
    unsafe {
        // Windows 的约定：进程里「第一次」调用 ShowWindow 时忽略 nCmdShow，改用启动方
        // STARTUPINFO.wShowWindow（例如 `Start-Process -WindowStyle Hidden`、计划任务等会传
        // SW_HIDE）。那样这一次 ShowWindow 就成了空操作、窗口仍然隐藏 —— 而隐藏窗口里的
        // WebView2 不会导航（真实 E2E 观测到 NavigateToString 后永远没有 NavigationCompleted）。
        // 所以首次调用后若仍不可见，立刻再显式 ShowWindow(SW_SHOWNORMAL) 一次（第二次起
        // nCmdShow 生效）。正常启动时首次调用就已可见，不会多调。
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        if !IsWindowVisible(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        }
        let _ = SetForegroundWindow(hwnd);
        let _ = UpdateWindow(hwnd);
    }
}

fn destroy_window(hwnd: HWND) {
    if is_live_hwnd(hwnd) {
        let _ = unsafe { DestroyWindow(hwnd) };
    }
}

/// 批次 11：向页面下发 `{type:"navigate", page}` 跳转指令。
fn post_navigate(webview: &wv2::ICoreWebView2, page: &str) -> bool {
    let json = serde_json::json!({ "type": "navigate", "page": page }).to_string();
    let json_w = wide(&json);
    match unsafe { webview.PostWebMessageAsJson(PCWSTR61(json_w.as_ptr())) } {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%page, %error, "web_settings navigate_post_failed");
            false
        }
    }
}

/// 把 `SettingsShared::config()` 的最新真值以 `PostWebMessageAsJson` 发给页面。
fn post_state(webview: &wv2::ICoreWebView2, shared: &Arc<SettingsShared>, meta: &Meta, reason: &str) {
    let config = shared.config();
    let hwnd = meta.hwnd();
    // 主题 / 最大化状态以窗口当前状态为准（批 3 起可能已经变化）；窗口已销毁时退回 meta 的初值。
    let (theme_dark, maximized) = {
        let ptr = unsafe { state_ptr(hwnd) };
        match unsafe { ptr.as_ref() } {
            Some(state) => (state.theme_dark, unsafe { IsZoomed(hwnd).as_bool() }),
            None => (meta.theme_dark, false),
        }
    };
    let save = shared.save_state();
    let diagnostics_text = shared.diagnostics();
    let log_dir = shared.log_dir();
    let undo_json = {
        let ptr = unsafe { state_ptr(hwnd) };
        match unsafe { ptr.as_ref() } {
            Some(state) => undo_state_json(
                state.reset_undo.as_ref(),
                state.reset_notice.as_deref(),
                state.reset_feedback_seq,
            ),
            None => undo_state_json(None, None, 0),
        }
    };
    let ui_meta = shared.ui_meta();
    let json = build_state_json_with_diagnostics(
        &config,
        meta,
        theme_dark,
        maximized,
        &save,
        reason,
        &diagnostics_text,
        &log_dir,
        &undo_json,
        &ui_meta,
    );
    let json_w = wide(&json);
    match unsafe { webview.PostWebMessageAsJson(PCWSTR61(json_w.as_ptr())) } {
        Ok(()) => tracing::info!(
            "web_settings state_posted reason={reason} theme={} theme_mode={} save={} bytes={}",
            if theme_dark { "dark" } else { "light" },
            config.theme.as_str(),
            save.as_str(),
            json.len()
        ),
        Err(error) => {
            tracing::warn!("web_settings state_post_failed reason={reason} error={error}");
        }
    }
}

// ============================================================================
// 单元测试（纯逻辑）
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn batch9_layout_set_roundtrips_and_clamps() {
        let mut config = meowody_core::Config::default();
        assert_eq!(apply_layout_set(&mut config, "layout_font_epx", &json!(0)), Ok(()));
        assert_eq!(config.lyric_cur_epx, 15);
        assert_eq!(apply_layout_set(&mut config, "layout_font_epx", &json!(99)), Ok(()));
        assert_eq!(config.lyric_cur_epx, 23);

        for (raw, expected) in [("compact", "compact"), ("balanced", "balanced"), ("rich", "rich")] {
            assert_eq!(
                apply_layout_set(&mut config, "layout_spacing_preset", &json!(raw)),
                Ok(())
            );
            assert_eq!(config.lyrics.spacing.preset.as_str(), expected);
        }
        for (key, raw, expected) in [
            ("layout_cover_spectrum_gap", json!(-5), 0u16),
            ("layout_cover_spectrum_gap", json!(40), 12),
            ("layout_spectrum_lyrics_gap", json!(9), 9),
            ("layout_spectrum_lyrics_gap", json!(99), 12),
            ("layout_next_line_offset", json!(99), 8),
            ("layout_cover_margin", json!(-2), 0),
            ("layout_cover_margin", json!(10), 6),
            ("layout_edge_fade", json!(500), 64),
            ("layout_box_width", json!(0), 0),
            ("layout_box_width", json!(-10), 96),
            ("layout_box_width", json!(105), 112),
            ("layout_box_width", json!(999), 320),
        ] {
            assert_eq!(apply_layout_set(&mut config, key, &raw), Ok(()), "key={key}");
            let actual = match key {
                "layout_cover_spectrum_gap" => config.lyrics.spacing.cover_spectrum_gap_epx as u16,
                "layout_spectrum_lyrics_gap" => config.lyrics.spacing.spectrum_lyrics_gap_epx as u16,
                "layout_next_line_offset" => config.lyrics.spacing.next_line_offset_epx as u16,
                "layout_cover_margin" => config.lyrics.spacing.cover_margin_epx as u16,
                "layout_edge_fade" => config.lyrics.spacing.lyric_edge_fade_epx as u16,
                "layout_box_width" => config.lyrics.spacing.lyric_box_width_epx,
                _ => unreachable!(),
            };
            assert_eq!(actual, expected, "key={key}");
        }
        assert_eq!(
            apply_layout_set(&mut config, "layout_transition_enabled", &json!(false)),
            Ok(())
        );
        assert!(!config.lyrics.motion.transition_enabled);
        for (raw, expected) in [("short", "short"), ("normal", "normal"), ("long", "long")] {
            assert_eq!(
                apply_layout_set(&mut config, "layout_motion_duration", &json!(raw)),
                Ok(())
            );
            assert_eq!(config.lyrics.motion.duration.as_str(), expected);
        }
    }

    #[test]
    fn batch9_layout_set_rejects_bad_values_without_mutating() {
        let mut config = meowody_core::Config::default();
        for (key, raw) in [
            ("layout_font_epx", json!(19.5)),
            ("layout_font_epx", json!(true)),
            ("layout_font_epx", json!("abc")),
            ("layout_font_epx", json!(null)),
            ("layout_spacing_preset", json!("loose")),
            ("layout_spacing_preset", json!(1)),
            ("layout_motion_duration", json!("instant")),
            ("layout_transition_enabled", json!("false")),
            ("layout_unknown", json!(1)),
        ] {
            let before = config.clone();
            assert!(
                apply_layout_set(&mut config, key, &raw).is_err(),
                "{key} {raw} must fail"
            );
            assert_eq!(config, before);
        }
    }

    #[test]
    fn batch9_layout_reset_preserves_lyrics_page_fields() {
        let mut config = meowody_core::Config {
            lyric_cur_epx: 22,
            ..Default::default()
        };
        config.lyrics.spacing.preset = meowody_core::config::LyricSpacingPreset::Rich;
        config.lyrics.spacing.cover_margin_epx = 5;
        config.lyrics.motion.transition_enabled = false;
        config.lyrics.motion.duration = meowody_core::config::LyricMotionDuration::Long;
        config.lyrics.layout.alignment = meowody_core::config::LyricAlignment::Center;
        config.lyrics.karaoke.feather_percent = 30;
        assert!(reset_layout_page(&mut config));
        assert_eq!(config.lyric_cur_epx, meowody_core::config::LYRIC_CUR_EPX_DEFAULT);
        assert_eq!(
            config.lyrics.spacing,
            meowody_core::config::LyricsSpacingConfig::default()
        );
        // v2.1 B3 §5.3：`lyrics.motion` 已移到歌词页 reset 范围，布局页 reset 不得动它。
        assert!(!config.lyrics.motion.transition_enabled);
        assert_eq!(
            config.lyrics.motion.duration,
            meowody_core::config::LyricMotionDuration::Long
        );
        assert_eq!(
            config.lyrics.layout.alignment,
            meowody_core::config::LyricAlignment::Center
        );
        assert_eq!(config.lyrics.karaoke.feather_percent, 30);
        assert!(!reset_layout_page(&mut config));
        // 歌词页 reset 接管 motion：换行过渡开关与时长一起回默认，且不动 spacing。
        assert!(reset_lyrics_page(&mut config));
        assert_eq!(
            config.lyrics.motion,
            meowody_core::config::LyricsMotionConfig::default()
        );
        assert_eq!(
            config.lyrics.spacing,
            meowody_core::config::LyricsSpacingConfig::default()
        );
        assert_eq!(
            config.lyrics.layout.alignment,
            meowody_core::config::LyricAlignment::Left,
            "歌词 reset 同时复位对齐（属于歌词页）"
        );
    }

    #[test]
    fn batch9_background_set_clamps_roundtrips_and_reset_keeps_hint() {
        let mut config = meowody_core::Config::default();
        config.background.coexist_hint_shown = true;
        assert_eq!(
            apply_background_set(&mut config, "background_base_layer", &json!(false)),
            Ok(())
        );
        assert!(!config.background.base_layer);
        assert_eq!(
            apply_background_set(&mut config, "background_cover_texture", &json!(false)),
            Ok(())
        );
        assert!(!config.background.cover_texture);
        assert_eq!(
            apply_background_set(&mut config, "background_texture_opacity", &json!(37)),
            Ok(())
        );
        assert_eq!(config.background.texture_opacity, 37);
        assert_eq!(
            apply_background_set(&mut config, "background_texture_opacity", &json!(999)),
            Ok(())
        );
        assert_eq!(config.background.texture_opacity, 100);
        assert_eq!(
            apply_background_set(&mut config, "background_strength", &json!(-8)),
            Ok(())
        );
        assert_eq!(config.background.strength, 0);
        for (raw, expected) in [
            ("neutral", "neutral"),
            ("cool", "cool"),
            ("warm", "warm"),
            ("cover", "cover"),
        ] {
            assert_eq!(
                apply_background_set(&mut config, "background_style", &json!(raw)),
                Ok(())
            );
            assert_eq!(config.background.style.as_str(), expected);
        }
        for (key, raw) in [
            ("background_style", json!("invalid")),
            ("background_style", json!("neon")),
            ("background_texture_opacity", json!(12.5)),
            ("background_base_layer", json!("yes")),
            ("background_unknown", json!(1)),
        ] {
            let before = config.background;
            assert!(apply_background_set(&mut config, key, &raw).is_err());
            assert_eq!(config.background, before);
        }
        assert!(reset_background_page(&mut config));
        assert!(config.background.coexist_hint_shown, "内部提示标记必须保留");
        assert_eq!(
            config.background.material,
            meowody_core::config::BackgroundMaterial::Transparent
        );
        assert_eq!(config.background.texture_opacity, 42);
        assert_eq!(config.background.strength, 32);
        assert!(config.background.base_layer && config.background.cover_texture);
        assert!(!reset_background_page(&mut config));
    }

    #[test]
    fn batch9_hotkeys_diagnostics_and_capture_source_apply_and_reset() {
        let mut config = meowody_core::Config::default();
        assert_eq!(apply_hotkeys_set(&mut config, "hotkeys_enabled", &json!(true)), Ok(()));
        assert!(config.hotkeys.enabled);
        assert!(apply_hotkeys_set(&mut config, "hotkeys_enabled", &json!("on")).is_err());
        assert!(reset_hotkeys_page(&mut config));
        assert!(!config.hotkeys.enabled);

        assert_eq!(
            apply_diagnostics_set(&mut config, "diagnostics_enabled", &json!(false)),
            Ok(())
        );
        assert!(!config.diagnostics.enabled);
        assert_eq!(
            apply_diagnostics_set(&mut config, "diagnostics_to_log", &json!(false)),
            Ok(())
        );
        assert!(!config.diagnostics.to_log);
        assert!(apply_diagnostics_set(&mut config, "diagnostics_to_log", &json!(null)).is_err());
        assert!(reset_diagnostics_page(&mut config));
        assert!(config.diagnostics.enabled && config.diagnostics.to_log);

        for raw in ["current-device", "all-apps", "current-media"] {
            assert_eq!(
                apply_spectrum_set(&mut config, "spectrum_capture_source", &json!(raw)),
                Ok(())
            );
            assert_eq!(config.spectrum.capture_source.as_str(), raw);
        }
        assert!(apply_spectrum_set(&mut config, "spectrum_capture_source", &json!("usb-mic")).is_err());
    }

    #[test]
    fn batch9_diagnostic_action_and_state_summary() {
        use crate::settings::SettingsAction;
        assert_eq!(
            parse_diagnostic_action(&json!({"action":"export"})),
            Ok(SettingsAction::ExportDiagnostics)
        );
        assert_eq!(
            parse_diagnostic_action(&json!({"action":"open_logs"})),
            Ok(SettingsAction::OpenLogFolder)
        );
        assert_eq!(
            parse_diagnostic_action(&json!({"action":"about"})),
            Ok(SettingsAction::ShowAbout)
        );
        assert!(parse_diagnostic_action(&json!({"action":"delete_logs"})).is_err());
        assert!(parse_diagnostic_action(&json!({"action":3})).is_err());

        let config = meowody_core::Config::default();
        let meta = Meta {
            hwnd: 0,
            created: Instant::now(),
            runtime_version: "159.0.4402.55".to_string(),
            debug_port: None,
            theme_dark: true,
        };
        let text = build_state_json_with_diagnostics(
            &config,
            &meta,
            true,
            false,
            &SaveState::Saved,
            "diagnostics",
            "媒体条风格：静水（stillwater）",
            Path::new(r"C:\Users\Tester\AppData\Local\Meowody\logs"),
            &undo_state_json(None, None, 0),
            &crate::settings::SettingsUiMeta::default(),
        );
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["diagnostics_text"], "媒体条风格：静水（stillwater）");
        assert!(value["meta"]["log_dir"].as_str().unwrap().ends_with("logs"));
        let c = &value["config"];
        assert_eq!(c["layout_font_epx"], config.lyric_cur_epx);
        assert_eq!(c["layout_spacing_preset"], config.lyrics.spacing.preset.as_str());
        assert_eq!(c["layout_box_width"], config.lyrics.spacing.lyric_box_width_epx);
        assert_eq!(c["layout_transition_enabled"], config.lyrics.motion.transition_enabled);
        assert_eq!(c["layout_motion_duration"], config.lyrics.motion.duration.as_str());
        assert_eq!(c["background_base_layer"], config.background.base_layer);
        assert_eq!(c["background_cover_texture"], config.background.cover_texture);
        assert_eq!(c["background_texture_opacity"], config.background.texture_opacity);
        assert_eq!(c["background_strength"], config.background.strength);
        assert_eq!(c["background_style"], config.background.style.as_str());
        assert_eq!(c["hotkeys_enabled"], config.hotkeys.enabled);
        assert_eq!(c["diagnostics_enabled"], config.diagnostics.enabled);
        assert_eq!(c["diagnostics_to_log"], config.diagnostics.to_log);
        assert_eq!(c["spectrum_capture_source"], "current-device");
    }

    #[test]
    fn batch9_embedded_html_has_real_controls_and_enabled_resets() {
        for marker in [
            "id=\"reset-layout\"",
            "data-layout-preset=\"compact\"",
            "data-layout-preset=\"balanced\"",
            "data-layout-preset=\"rich\"",
            "data-layout-duration=\"short\"",
            "data-layout-duration=\"normal\"",
            "data-layout-duration=\"long\"",
            "data-key=\"layout_transition_enabled\"",
            "data-key=\"background_base_layer\"",
            "data-key=\"background_cover_texture\"",
            "data-bg-range=\"background_texture_opacity\"",
            "data-bg-range=\"background_strength\"",
            "data-bg-style=\"neutral\"",
            "data-bg-style=\"cover\"",
            "id=\"reset-background\"",
            "data-key=\"hotkeys_enabled\"",
            "id=\"reset-hotkeys\"",
            "data-capture-source=\"current-device\"",
            "data-capture-source=\"all-apps\"",
            "data-capture-source=\"current-media\"",
            "id=\"spectrum-capture-current-media\"",
            "data-key=\"diagnostics_enabled\"",
            "data-key=\"diagnostics_to_log\"",
            "id=\"diagnostics-summary-text\"",
            "id=\"diagnostics-copy\"",
            "id=\"diagnostics-export\"",
            "id=\"diagnostics-open-logs\"",
            "id=\"diagnostics-about\"",
            "id=\"reset-diagnostics\"",
        ] {
            assert!(WEB_SETTINGS_HTML.contains(marker), "embedded page missing {marker}");
        }
    }

    #[test]
    fn batch9_user_data_dir_respects_test_override() {
        let temp = Path::new(r"C:\Temp");
        let custom = std::ffi::OsString::from(r"C:\Temp\meowody-wv2-profile");
        assert_eq!(
            resolve_user_data_dir(Some(custom), None, temp),
            PathBuf::from(r"C:\Temp\meowody-wv2-profile")
        );
        assert_eq!(
            resolve_user_data_dir(None, Some(std::ffi::OsString::from(r"C:\Users\A\AppData\Local")), temp),
            PathBuf::from(r"C:\Users\A\AppData\Local\Meowody\webview2")
        );
        assert_eq!(
            resolve_user_data_dir(Some(std::ffi::OsString::new()), None, temp),
            Path::new(r"C:\Temp").join("Meowody").join("webview2")
        );
    }

    #[test]
    fn controller_invalid_state_error_is_detected() {
        // 回调路径：Err(Error { code: HRESULT(0x8007139F), message: "组或资源的状态不是执行请求操作的正确状态。" })
        let callback = "WebView2 控制器创建失败：WebView2 控制器回调失败：Err(Error { code: HRESULT(0x8007139F), message: \"组或资源的状态不是执行请求操作的正确状态。\" })";
        assert!(is_controller_invalid_state(callback));
        // 直调路径：CreateCoreWebView2Controller 调用失败：Error { code: HRESULT(0x8007139F), .. }
        let direct = "CreateCoreWebView2Controller 调用失败：Error { code: HRESULT(0x8007139F), message: \"组或资源的状态不是执行请求操作的正确状态。\" }";
        assert!(is_controller_invalid_state(direct));
        // 小写十六进制也不漏判
        assert!(is_controller_invalid_state("x HRESULT(0x8007139f) x"));
        // 其余错误不触发重试
        assert!(!is_controller_invalid_state("CreateWindowExW 失败：窗口类不存在"));
        assert!(!is_controller_invalid_state("等待 WebView2 控制器创建回调超时（30 s）"));
        assert!(!is_controller_invalid_state(
            "未检测到 WebView2 Evergreen Runtime（GetAvailableCoreWebView2BrowserVersionString 未返回版本）"
        ));
    }

    #[test]
    fn json_inputs_are_validated() {
        assert_eq!(json_to_int(&serde_json::json!(15)), Some(15));
        assert_eq!(json_to_int(&serde_json::json!(15.0)), Some(15));
        assert_eq!(json_to_int(&serde_json::json!(15.4)), Some(15));
        assert_eq!(json_to_int(&serde_json::json!("15")), Some(15));
        assert_eq!(json_to_int(&serde_json::json!(true)), None);
        assert_eq!(json_to_int(&serde_json::json!(null)), None);
        assert_eq!(json_to_int(&serde_json::json!("abc")), None);

        assert_eq!(json_to_bool(&serde_json::json!(true)), Some(true));
        assert_eq!(json_to_bool(&serde_json::json!(false)), Some(false));
        assert_eq!(json_to_bool(&serde_json::json!(1)), Some(true));
        assert_eq!(json_to_bool(&serde_json::json!(0)), Some(false));
        assert_eq!(json_to_bool(&serde_json::json!("true")), None);
        assert_eq!(json_to_bool(&serde_json::json!(2)), Some(true));
        assert_eq!(json_to_bool(&serde_json::json!(null)), None);
    }

    #[test]
    fn browser_args_always_disable_occlusion_and_merge_debug_port() {
        let plain = build_browser_args(None);
        assert_eq!(plain, "--disable-features=CalculateNativeWinOcclusion");
        let with_port = build_browser_args(Some("9222"));
        assert_eq!(
            with_port,
            "--disable-features=CalculateNativeWinOcclusion --remote-debugging-port=9222"
        );
        assert_eq!(with_port.matches("--disable-features=").count(), 1);
        assert!(with_port.contains("--remote-debugging-port=9222"));
    }

    #[test]
    fn state_json_matches_protocol() {
        let config = meowody_core::Config::default();
        let meta = Meta {
            hwnd: 0,
            created: Instant::now(),
            runtime_version: "159.0.4402.55".to_string(),
            debug_port: None,
            theme_dark: true,
        };
        let text = build_state_json(&config, &meta, true, false, &SaveState::Saved, "ready");
        let value: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        assert_eq!(value["type"], "state");
        assert_eq!(value["reason"], "ready");
        assert_eq!(value["config"]["avoid_icons"], config.avoid_icons);
        assert_eq!(value["config"]["theme"], "auto");
        // 已删除的字段不得再出现在 state.config；`media_bar_scene` 仅作只读诊断摘要保留。
        let config_obj = value["config"].as_object().expect("config object");
        for gone in [
            "cover_tint",
            "current_line_cover_tint",
            "media_bar_bottom_wave",
            "media_bar_lyric_shroud",
        ] {
            assert!(
                !config_obj.contains_key(gone),
                "state.config 不得再下发已删除字段 {gone}"
            );
        }
        assert_eq!(value["config"]["media_bar_scene"], "stillwater");
        assert_eq!(value["config"]["media_bar_cover_glow"], true);
        // 全部预览后端已删除：state 不再下发 `previews` 键；effective 不再携带护罩字段。
        assert!(
            value.get("previews").is_none(),
            "state 不得再下发已删除的 previews 字段"
        );
        let eff_lyrics = &value["effective"]["lyrics"];
        for gone in ["shroud_effective", "shroud_note", "shroud_note_code"] {
            assert!(
                eff_lyrics.get(gone).is_none(),
                "effective.lyrics 不得再下发已删除的护罩字段 {gone}"
            );
        }
        assert!(
            eff_lyrics["legibility"].get("shroud_base_alpha").is_none(),
            "effective.lyrics.legibility 不得再下发 shroud_base_alpha"
        );
        assert!(
            eff_lyrics["legibility"]["scrim"]["alpha"].is_number(),
            "自动柔罩 scrim 必须保留"
        );
        assert_eq!(value["config"]["background_material"], "transparent");
        assert_eq!(value["config"]["keep_when_idle"], config.background.keep_when_idle);
        assert_eq!(value["config"]["hover_time"], config.lyrics.hover_time);
        assert_eq!(value["config"]["hover_time"], false);
        assert_eq!(value["meta"]["runtime_version"], "159.0.4402.55");
        assert_eq!(value["meta"]["theme"], "dark");
        assert_eq!(value["meta"]["theme_mode"], "auto");
        assert_eq!(value["meta"]["maximized"], false);
        assert_eq!(value["meta"]["version"], env!("CARGO_PKG_VERSION"));
        assert!(value["meta"]["debug_port"].is_null());
        assert_eq!(value["meta"]["protocol"], 2);
        assert_eq!(value["save"]["state"], "saved");
        assert!(value["save"]["message"].is_null());

        // 保存失败：state=failed 并带原因；主题切换后的浅色也如实反映。
        let failed = SaveState::Failed("permission denied".to_string());
        let text = build_state_json(&config, &meta, false, true, &failed, "theme");
        let value: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        assert_eq!(value["meta"]["theme"], "light");
        assert_eq!(value["meta"]["maximized"], true);
        assert_eq!(value["save"]["state"], "failed");
        assert_eq!(value["save"]["message"], "permission denied");
    }

    #[test]
    fn explicit_theme_mode_wins_over_system() {
        assert!(effective_theme_dark(ThemeMode::Dark));
        assert!(!effective_theme_dark(ThemeMode::Light));
    }

    // ---- 批次 5：频谱页 set 消息的校验 / 夹取 / 纯函数应用 ---------------------

    #[test]
    fn apply_spectrum_set_roundtrips_all_styles_and_color_sources() {
        use serde_json::json;
        let mut config = meowody_core::Config::default();
        // 默认 = 面积图 + 跟随文字前景色（不改默认样式/取色来源）。
        assert_eq!(config.spectrum.style, SpectrumStyle::Area);
        assert_eq!(config.spectrum.color_source, SpectrumColorSource::Foreground);

        for style in SpectrumStyle::ALL {
            assert_eq!(
                apply_spectrum_set(&mut config, "spectrum_style", &json!(style.as_str())),
                Ok(())
            );
            assert_eq!(config.spectrum.style, style);
        }
        // v11：底边声波不再是频谱样式 —— 设置页传入旧值必须被拒绝，不能写回配置。
        assert!(
            apply_spectrum_set(&mut config, "spectrum_style", &json!("bottom_wave")).is_err(),
            "旧 bottom_wave 值不再是合法主频谱样式"
        );
        assert_eq!(config.spectrum.style, SpectrumStyle::Area, "拒绝后保持原值");
        // 旧配置里的 `"style": "bottom_wave"` 只读兼容为默认面积样式，再次序列化不写回旧值。
        let legacy: meowody_core::Config =
            serde_json::from_str(r#"{"spectrum":{"style":"bottom_wave"}}"#).expect("legacy parse");
        assert_eq!(legacy.spectrum.style, SpectrumStyle::Area);
        let saved = serde_json::to_string(&legacy).expect("serialize");
        assert!(saved.contains("\"style\":\"area\""), "wire value: {saved}");
        assert!(!saved.contains("\"style\":\"bottom_wave\""), "不得写回旧样式: {saved}");

        for source in ["foreground", "cover"] {
            assert_eq!(
                apply_spectrum_set(&mut config, "spectrum_color_source", &json!(source)),
                Ok(())
            );
            assert_eq!(config.spectrum.color_source.as_str(), source);
        }
        assert_eq!(
            apply_spectrum_set(&mut config, "spectrum_enabled", &json!(false)),
            Ok(())
        );
        assert!(!config.spectrum.enabled);
        assert_eq!(
            apply_spectrum_set(&mut config, "spectrum_relative_gain", &json!(false)),
            Ok(())
        );
        assert!(!config.spectrum.relative_gain);
    }

    #[test]
    fn apply_spectrum_set_clamps_out_of_range_numbers() {
        use serde_json::json;
        let mut config = meowody_core::Config::default();
        let cases = [
            ("spectrum_band_count", json!(0), json!(9)),
            ("spectrum_band_count", json!(999), json!(32)),
            ("spectrum_height_percent", json!(1), json!(30)),
            ("spectrum_height_percent", json!(500), json!(100)),
            ("spectrum_sensitivity_percent", json!(-20), json!(10)),
            ("spectrum_sensitivity_percent", json!(9), json!(10)),
            ("spectrum_sensitivity_percent", json!(150), json!(150)),
            ("spectrum_sensitivity_percent", json!(250), json!(150)),
            ("spectrum_sample_hz", json!(1), json!(5)),
            ("spectrum_sample_hz", json!(240), json!(30)),
        ];
        for (key, raw, expected) in cases {
            assert_eq!(apply_spectrum_set(&mut config, key, &raw), Ok(()), "{key}={raw}");
            let actual = match key {
                "spectrum_band_count" => json!(config.spectrum.band_count),
                "spectrum_height_percent" => json!(config.spectrum.height_percent),
                "spectrum_sensitivity_percent" => json!(config.spectrum.sensitivity_percent),
                _ => json!(config.spectrum.sample_hz),
            };
            assert_eq!(actual, expected, "{key}={raw} must clamp");
        }
    }

    #[test]
    fn apply_spectrum_set_rejects_bad_values_without_touching_config() {
        use serde_json::json;
        let mut config = meowody_core::Config::default();
        config.spectrum.style = SpectrumStyle::Mirror;
        config.spectrum.band_count = 20;
        let before = serde_json::to_value(&config).expect("serialize");

        let bad = [
            ("spectrum_style", json!("glitter")),
            ("spectrum_style", json!(3)),
            ("spectrum_style", json!(null)),
            ("spectrum_color_source", json!("rainbow")),
            ("spectrum_color_source", json!(true)),
            ("spectrum_band_count", json!("twelve")),
            ("spectrum_band_count", json!([])),
            ("spectrum_height_percent", json!(true)),
            ("spectrum_sample_hz", json!(null)),
            ("spectrum_enabled", json!("false")),
            ("spectrum_relative_gain", json!("yes")),
            ("spectrum_unknown_knob", json!(1)),
            ("spectrum_", json!(1)),
        ];
        for (key, raw) in bad {
            assert!(
                apply_spectrum_set(&mut config, key, &raw).is_err(),
                "{key}={raw} must reject"
            );
        }
        assert_eq!(serde_json::to_value(&config).expect("serialize"), before);
        // 越界数字不是「坏值」：夹取成功而非拒绝。
        assert_eq!(
            apply_spectrum_set(&mut config, "spectrum_band_count", &json!(-1)),
            Ok(())
        );
        assert_eq!(config.spectrum.band_count, 9);
        // 小数与既有 `json_to_int` 协议一致：四舍五入为整数后写入（12.5 → 13）。
        assert_eq!(
            apply_spectrum_set(&mut config, "spectrum_band_count", &json!(12.5)),
            Ok(())
        );
        assert_eq!(config.spectrum.band_count, 13);
        // 布尔键沿用 `json_to_bool` 的 0/1 数字协议：1 → true。
        assert_eq!(
            apply_spectrum_set(&mut config, "spectrum_relative_gain", &json!(1)),
            Ok(())
        );
        assert!(config.spectrum.relative_gain);
    }

    #[test]
    fn batch11_navigate_page_whitelist_and_html_handler() {
        for p in SETTINGS_PAGES {
            assert!(is_valid_settings_page(p));
        }
        assert_eq!(SETTINGS_PAGES.len(), 8);
        assert!(is_valid_settings_page("diagnostics"));
        assert!(!is_valid_settings_page("unknown"));
        assert!(!is_valid_settings_page(""));
        assert!(WEB_SETTINGS_HTML.contains("message.type === 'navigate'"));
        assert!(WEB_SETTINGS_HTML.contains("navigate(message.page)"));
    }

    #[test]
    fn state_json_exposes_spectrum_page_fields() {
        let mut config = meowody_core::Config::default();
        config.spectrum.style = SpectrumStyle::Dots;
        config.spectrum.color_source = SpectrumColorSource::Cover;
        config.spectrum.band_count = 24;
        config.spectrum.height_percent = 75;
        config.spectrum.sensitivity_percent = 60;
        config.spectrum.sample_hz = 20;
        config.spectrum.relative_gain = false;
        let meta = Meta {
            hwnd: 0,
            created: Instant::now(),
            runtime_version: "test".to_string(),
            debug_port: None,
            theme_dark: false,
        };
        let text = build_state_json(&config, &meta, false, false, &SaveState::Saved, "ready");
        let value: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        let spectrum = &value["config"];
        assert_eq!(spectrum["spectrum_style"], "dots");
        assert_eq!(spectrum["spectrum_color_source"], "cover");
        assert_eq!(spectrum["spectrum_band_count"], 24);
        assert_eq!(spectrum["spectrum_height_percent"], 75);
        assert_eq!(spectrum["spectrum_sensitivity_percent"], 60);
        assert_eq!(spectrum["spectrum_sample_hz"], 20);
        assert_eq!(spectrum["spectrum_relative_gain"], false);
        assert_eq!(spectrum["spectrum_enabled"], true);

        // 默认配置：面积图 + 跟随文字前景色（不放宽既有默认值）。
        let defaults = meowody_core::Config::default();
        let value: serde_json::Value = serde_json::from_str(&build_state_json(
            &defaults,
            &meta,
            false,
            false,
            &SaveState::Saved,
            "ready",
        ))
        .expect("valid json");
        assert_eq!(value["config"]["spectrum_style"], "area");
        assert_eq!(value["config"]["spectrum_color_source"], "foreground");
    }

    /// 灵敏度滑杆范围与 core 常量对齐（10..=150，默认 100），设置层夹取后 state 如实回读。
    #[test]
    fn spectrum_sensitivity_range_matches_core_and_html_slider() {
        assert_eq!(SPECTRUM_SENSITIVITY_MIN_PERCENT, 10);
        assert_eq!(SPECTRUM_SENSITIVITY_MAX_PERCENT, 150);
        let mut config = meowody_core::Config::default();
        assert_eq!(
            config.spectrum.sensitivity_percent,
            meowody_core::config::SPECTRUM_SENSITIVITY_DEFAULT_PERCENT
        );
        assert_eq!(config.spectrum.sensitivity_percent, 100);
        for (raw, expected) in [
            (10, 10u8),
            (100, 100),
            (150, 150),
            (5, 10),
            (151, 150),
            (999, 150),
            (-999, 10),
        ] {
            assert_eq!(
                apply_spectrum_set(&mut config, "spectrum_sensitivity_percent", &json!(raw)),
                Ok(()),
                "raw={raw}"
            );
            assert_eq!(config.spectrum.sensitivity_percent, expected, "raw={raw}");
        }
        let meta = Meta {
            hwnd: 0,
            created: Instant::now(),
            runtime_version: "test".to_string(),
            debug_port: None,
            theme_dark: true,
        };
        config.spectrum.sensitivity_percent = 150;
        let value: serde_json::Value = serde_json::from_str(&build_state_json(
            &config,
            &meta,
            true,
            false,
            &SaveState::Saved,
            "apply",
        ))
        .expect("valid json");
        assert_eq!(value["config"]["spectrum_sensitivity_percent"], 150);

        // 页面滑杆属性：min=10 / max=150 / step=10 / 默认 100，且仍绑定同一个 set 键。
        let anchor = WEB_SETTINGS_HTML
            .find("id=\"spec-sensitivity\"")
            .expect("embedded page missing #spec-sensitivity slider");
        let tag_start = WEB_SETTINGS_HTML[..anchor].rfind('<').expect("slider tag start");
        let tag_end = anchor + WEB_SETTINGS_HTML[anchor..].find('>').expect("slider tag end");
        let tag = &WEB_SETTINGS_HTML[tag_start..=tag_end];
        for needle in [
            "type=\"range\"",
            "min=\"10\"",
            "max=\"150\"",
            "step=\"10\"",
            "value=\"100\"",
            "data-spectrum-key=\"spectrum_sensitivity_percent\"",
        ] {
            assert!(tag.contains(needle), "灵敏度滑杆缺少属性 {needle}: {tag}");
        }
    }

    // ---- 批次 6：「媒体条与布局」卡片的「悬停显示时间」开关 -------------------------

    #[test]
    fn hover_time_switch_is_wired_between_page_and_config() {
        // 内嵌页面（由模板生成）确实带这个开关，且默认不勾选（`checked` 由 state 回填）。
        assert!(WEB_SETTINGS_HTML.contains("data-key=\"hover_time\""));
        assert!(WEB_SETTINGS_HTML.contains("id=\"label-hover-time\""));
        assert!(WEB_SETTINGS_HTML.contains("悬停显示时间"));
        // 默认关：配置默认值与页面初始状态一致。
        let defaults = meowody_core::Config::default();
        assert!(!defaults.lyrics.hover_time, "hover 时间小字必须默认关闭");
        let meta = Meta {
            hwnd: 0,
            created: Instant::now(),
            runtime_version: "test".to_string(),
            debug_port: None,
            theme_dark: true,
        };
        let value: serde_json::Value = serde_json::from_str(&build_state_json(
            &defaults,
            &meta,
            true,
            false,
            &SaveState::Saved,
            "ready",
        ))
        .expect("valid json");
        assert_eq!(value["config"]["hover_time"], false);

        // 打开后 state 如实回传 true，页面据此把开关回填为勾选。
        let mut config = meowody_core::Config::default();
        config.lyrics.hover_time = true;
        let value: serde_json::Value = serde_json::from_str(&build_state_json(
            &config,
            &meta,
            true,
            false,
            &SaveState::Saved,
            "apply",
        ))
        .expect("valid json");
        assert_eq!(value["config"]["hover_time"], true);

        // 页面里每个 `input[data-key]` 开关都必须在 state.config 中有同名键，否则无法回填；
        // 「媒体条与布局」卡片剩下的布尔项都能在页面上找到开关。
        let config_obj = value["config"].as_object().expect("config object");
        for key in [
            "avoid_icons",
            "hover_time",
            "spectrum_enabled",
            "spectrum_relative_gain",
        ] {
            assert!(config_obj.contains_key(key), "state.config missing switch key {key}");
            assert!(
                WEB_SETTINGS_HTML.contains(&format!("data-key=\"{key}\"")),
                "embedded page missing switch data-key={key}"
            );
        }
        // `keep_when_idle`：外观页开关行已删除，只保留背景页的 `data-bg-key` 控件；
        // set 协议键与 state.config 回填键不变。
        assert!(
            config_obj.contains_key("keep_when_idle"),
            "state.config missing keep_when_idle"
        );
        assert!(
            WEB_SETTINGS_HTML.contains("data-bg-key=\"keep_when_idle\""),
            "embedded page missing background keep_when_idle control"
        );
        assert!(
            !WEB_SETTINGS_HTML.contains("data-key=\"keep_when_idle\""),
            "外观页 keep_when_idle 开关行应已删除（只剩背景页 data-bg-key 控件）"
        );
    }

    // ---- 批次 7（精简）：媒体条光效（封面柔光）的 set 校验与 state 暴露 -----------------------

    #[test]
    fn apply_media_bar_set_roundtrips_cover_glow() {
        use serde_json::json;
        let mut config = meowody_core::Config::default();
        assert_eq!(config.media_bar, MediaBarConfig::default());
        assert!(config.media_bar.cover_glow, "封面柔光默认开");
        assert_eq!(config.media_bar.scene.as_str(), "stillwater");
        // 只改 `media_bar` 的封面柔光，不触碰其它字段（尤其不写 `spectrum.style`）。
        let style_before = config.spectrum.style;
        for requested in [false, true] {
            assert_eq!(
                apply_media_bar_set(&mut config, "media_bar_cover_glow", &json!(requested)),
                Ok(())
            );
            assert_eq!(config.media_bar.cover_glow, requested);
            assert_eq!(
                config.spectrum.style, style_before,
                "media_bar_cover_glow must not touch spectrum"
            );
            assert_eq!(config.media_bar.scene.as_str(), "stillwater");
        }
        // 已删除的可写键（场景 / 底边声波叠加层 / 歌词护罩）即使带合法值也按未知键拒绝，且不改配置。
        let before = config.clone();
        for (key, raw) in [
            ("media_bar_scene", json!("stillwater")),
            ("media_bar_scene", json!("nightflight")),
            ("media_bar_bottom_wave", json!(true)),
            ("media_bar_bottom_wave", json!(false)),
            ("media_bar_lyric_shroud", json!(true)),
            ("media_bar_lyric_shroud", json!(false)),
        ] {
            assert_eq!(
                apply_media_bar_set(&mut config, key, &raw),
                Err("unknown_key"),
                "{key}={raw}"
            );
            assert_eq!(config, before, "rejected {key}={raw} must not touch config");
        }
        // 场景字段仍可序列化往返（当前只有静水）。
        let saved = serde_json::to_string(&config).expect("serialize");
        assert!(saved.contains("\"stillwater\""), "wire value: {saved}");
        assert!(
            !saved.contains("lyric_shroud"),
            "歌词护罩字段应已从配置序列化中删除: {saved}"
        );
        let loaded: meowody_core::Config = serde_json::from_str(&saved).expect("deserialize");
        assert_eq!(loaded, config);
    }

    #[test]
    fn apply_media_bar_set_rejects_bad_values_without_touching_config() {
        use serde_json::json;
        let mut config = meowody_core::Config::default();
        let before = config.clone();
        let cases = [
            ("media_bar_cover_glow", json!("true"), "not_a_bool"),
            ("media_bar_cover_glow", json!(null), "not_a_bool"),
            // 歌词护罩已整体删除：旧键无论取值都按未知键拒绝。
            ("media_bar_lyric_shroud", json!(true), "unknown_key"),
            ("media_bar_lyric_shroud", json!(false), "unknown_key"),
            ("media_bar_lyric_shroud", json!("yes"), "unknown_key"),
            ("media_bar_scene", json!("stillwater"), "unknown_key"),
            ("media_bar_scene", json!(3), "unknown_key"),
            ("media_bar_bottom_wave", json!(true), "unknown_key"),
            ("media_bar_bogus", json!(true), "unknown_key"),
        ];
        for (key, raw, expected) in cases {
            assert_eq!(
                apply_media_bar_set(&mut config, key, &raw),
                Err(expected),
                "{key}={raw}"
            );
            assert_eq!(config, before, "rejected {key}={raw} must not touch config");
        }
    }

    #[test]
    fn state_json_exposes_media_bar_fields_and_html_matches() {
        let meta = Meta {
            hwnd: 0,
            created: Instant::now(),
            runtime_version: "test".to_string(),
            debug_port: None,
            theme_dark: true,
        };
        let defaults = meowody_core::Config::default();
        let value: serde_json::Value = serde_json::from_str(&build_state_json(
            &defaults,
            &meta,
            true,
            false,
            &SaveState::Saved,
            "ready",
        ))
        .expect("valid json");
        // 只读诊断摘要字段：场景固定静水（页面不再有场景选择）。
        assert_eq!(value["config"]["media_bar_scene"], "stillwater");
        assert_eq!(value["config"]["media_bar_cover_glow"], true);
        assert!(value["config"].get("media_bar_bottom_wave").is_none());
        assert!(
            value["config"].get("media_bar_lyric_shroud").is_none(),
            "state.config 不得再下发已删除的 media_bar_lyric_shroud"
        );
        assert!(value.get("previews").is_none(), "state 不得再下发 previews");

        let mut config = meowody_core::Config::default();
        config.media_bar.cover_glow = false;
        let value: serde_json::Value = serde_json::from_str(&build_state_json(
            &config,
            &meta,
            true,
            false,
            &SaveState::Saved,
            "apply",
        ))
        .expect("valid json");
        assert_eq!(value["config"]["media_bar_scene"], "stillwater");
        assert_eq!(value["config"]["media_bar_cover_glow"], false);
        assert!(value["config"].get("media_bar_lyric_shroud").is_none());

        // 页面「媒体条光效」只剩封面柔光一个开关；场景选择 / 场景复位 / 底边声波 / 歌词护罩 UI 必须已删除。
        assert!(
            WEB_SETTINGS_HTML.contains("data-key=\"media_bar_cover_glow\""),
            "embedded page missing media_bar_cover_glow switch"
        );
        for gone in [
            "data-scene",
            "scene-reset",
            "scene-custom-pill",
            "scene_preset",
            "media_bar_bottom_wave",
            "media_bar_lyric_shroud",
            "lyric-shroud",
            "lyric_shroud",
            "label-mb-shroud",
            "歌词护罩",
            "应用当前场景的默认光效",
        ] {
            assert!(
                !WEB_SETTINGS_HTML.contains(gone),
                "页面仍残留已删除的场景/声波/护罩 UI: {gone}"
            );
        }
    }

    // ---- 批次 8：歌词页（state / set / reset + 页面标记）-----------------------------------

    #[test]
    fn apply_lyrics_set_roundtrips_all_keys() {
        use serde_json::json;
        let mut config = meowody_core::Config::default();

        // 默认值（页面首次回填 & 「恢复默认」的基准）。
        assert!(config.lyrics.enabled);
        assert!(!config.lyrics.offline);
        assert_eq!(config.lyrics.conversion, ConversionMode::None);
        assert!(config.lyrics.text.filter_credits);
        assert!(config.lyrics.text.filter_placeholders);
        assert!(config.lyrics.text.hide_kana_annotations);
        assert!(!config.lyrics.text.hide_bracket_annotations);
        assert!(config.lyrics.cache_no_lyrics);
        assert!(config.lyrics.karaoke.enabled);
        assert_eq!(config.lyrics.karaoke.feather_percent, 10);
        assert_eq!(config.lyrics.karaoke.lit_color, LyricColorPreset::White);
        assert_eq!(config.lyrics.karaoke.rest_color, LyricColorPreset::White);
        assert_eq!(config.lyrics.karaoke.lit_opacity, 100);
        assert_eq!(config.lyrics.karaoke.rest_opacity, 80);
        assert_eq!(config.lyrics.layout.alignment, LyricAlignment::Left);
        assert!(!config.lyrics.layout.center_last_only);
        assert!(config.lyrics.layout.animate_centering);
        // v15 默认值：网易云 + QQ 开启、酷狗/汽水默认关；逐字优先 / 译文音译并存 / v2 管线默认开；
        // 本地目录默认空、本地库默认仅兜底、重试预算 0（= 默认上限 10 次）。
        assert_eq!(
            config.lyrics.sources.enabled,
            vec!["netease".to_string(), "qq".to_string()],
            "v15 默认只开网易云 + QQ"
        );
        assert!(config.lyrics.sources.priority.is_empty());
        assert_eq!(config.lyrics.sources.online_rule, LyricsOnlineRule::Default);
        assert!(config.lyrics.sources.prefer_word_by_word);
        assert!(config.lyrics.local.directories.is_empty());
        assert_eq!(config.lyrics.local.mode, LyricsLocalMode::FallbackOnly);
        assert!(config.lyrics.bilingual.keep_translation_with_romanization);
        assert_eq!(config.lyrics.retry_budget, 0);
        assert!(config.lyrics.pipeline_v2);

        // 布尔键：每个键 false / true 各写一次都能回读。
        let bool_keys = [
            "lyrics_enabled",
            "lyrics_offline",
            "lyrics_filter_credits",
            "lyrics_filter_placeholders",
            "lyrics_hide_kana",
            "lyrics_hide_brackets",
            "lyrics_cache_no_lyrics",
            "lyrics_karaoke_enabled",
            "lyrics_center_last_only",
            "lyrics_animate_centering",
            "lyrics_prefer_word_by_word",
            "lyrics_pipeline_v2",
            "lyrics_bilingual_coexist",
            "lyrics_source_netease",
            "lyrics_source_qq",
            "lyrics_source_kugou",
            "lyrics_source_soda",
        ];
        let read_bool = |config: &meowody_core::Config, key: &str| -> bool {
            match key {
                "lyrics_enabled" => config.lyrics.enabled,
                "lyrics_offline" => config.lyrics.offline,
                "lyrics_filter_credits" => config.lyrics.text.filter_credits,
                "lyrics_filter_placeholders" => config.lyrics.text.filter_placeholders,
                "lyrics_hide_kana" => config.lyrics.text.hide_kana_annotations,
                "lyrics_hide_brackets" => config.lyrics.text.hide_bracket_annotations,
                "lyrics_cache_no_lyrics" => config.lyrics.cache_no_lyrics,
                "lyrics_karaoke_enabled" => config.lyrics.karaoke.enabled,
                "lyrics_center_last_only" => config.lyrics.layout.center_last_only,
                "lyrics_animate_centering" => config.lyrics.layout.animate_centering,
                "lyrics_prefer_word_by_word" => config.lyrics.sources.prefer_word_by_word,
                "lyrics_pipeline_v2" => config.lyrics.pipeline_v2,
                "lyrics_bilingual_coexist" => config.lyrics.bilingual.keep_translation_with_romanization,
                "lyrics_source_netease" => config
                    .lyrics
                    .sources
                    .enabled
                    .iter()
                    .any(|id| id == LYRICS_SOURCE_NETEASE),
                "lyrics_source_qq" => config.lyrics.sources.enabled.iter().any(|id| id == LYRICS_SOURCE_QQ),
                "lyrics_source_kugou" => config.lyrics.sources.enabled.iter().any(|id| id == LYRICS_SOURCE_KUGOU),
                "lyrics_source_soda" => config.lyrics.sources.enabled.iter().any(|id| id == LYRICS_SOURCE_SODA),
                other => panic!("unexpected lyrics bool key {other}"),
            }
        };
        for key in bool_keys {
            let default = read_bool(&config, key);
            for requested in [!default, default] {
                assert_eq!(apply_lyrics_set(&mut config, key, &json!(requested)), Ok(()), "{key}");
                assert_eq!(read_bool(&config, key), requested, "{key}={requested}");
            }
        }
        // `json_to_bool` 的 0/1 数字协议沿用其它页。
        assert_eq!(apply_lyrics_set(&mut config, "lyrics_enabled", &json!(0)), Ok(()));
        assert!(!config.lyrics.enabled);
        assert_eq!(apply_lyrics_set(&mut config, "lyrics_enabled", &json!(1)), Ok(()));
        assert!(config.lyrics.enabled);

        // 枚举键：三种繁简转换、三种对齐、十二种颜色（已唱 / 未唱各自往返，集合来自 LyricColorPreset::ALL）。
        for mode in ConversionMode::ALL {
            assert_eq!(
                apply_lyrics_set(&mut config, "lyrics_conversion", &json!(mode.as_str())),
                Ok(())
            );
            assert_eq!(config.lyrics.conversion, mode);
        }
        for alignment in LyricAlignment::ALL {
            assert_eq!(
                apply_lyrics_set(&mut config, "lyrics_alignment", &json!(alignment.as_str())),
                Ok(())
            );
            assert_eq!(config.lyrics.layout.alignment, alignment);
        }
        for color in LyricColorPreset::ALL {
            for key in ["lyrics_lit_color", "lyrics_rest_color"] {
                assert_eq!(
                    apply_lyrics_set(&mut config, key, &json!(color.as_str())),
                    Ok(()),
                    "{key}"
                );
                let actual = if key == "lyrics_lit_color" {
                    config.lyrics.karaoke.lit_color
                } else {
                    config.lyrics.karaoke.rest_color
                };
                assert_eq!(actual, color, "{key}");
            }
        }
        // 逐字擦亮：7 个合法档位原样往返。
        for step in LYRICS_FEATHER_STEPS {
            assert_eq!(
                apply_lyrics_set(&mut config, "lyrics_feather_percent", &json!(step)),
                Ok(())
            );
            assert_eq!(config.lyrics.karaoke.feather_percent, step);
        }
        // 不透明度（批次 8 解耦）：7 个合法档位原样往返，绝对百分比。
        for level in LYRICS_OPACITY_LEVELS {
            for key in ["lyrics_lit_opacity", "lyrics_rest_opacity"] {
                assert_eq!(apply_lyrics_set(&mut config, key, &json!(level)), Ok(()), "{key}");
                let actual = if key == "lyrics_lit_opacity" {
                    config.lyrics.karaoke.lit_opacity
                } else {
                    config.lyrics.karaoke.rest_opacity
                };
                assert_eq!(actual, level, "{key}={level}");
            }
        }
        // v15 枚举键：在线取词规则四档 / 本地库模式三档往返，且线值与 serde snake_case 完全一致。
        for (wire, rule) in LYRICS_ONLINE_RULE_VALUES {
            assert_eq!(
                apply_lyrics_set(&mut config, "lyrics_online_rule", &json!(wire)),
                Ok(()),
                "{wire}"
            );
            assert_eq!(config.lyrics.sources.online_rule, rule, "{wire}");
            assert_eq!(lyrics_online_rule_str(rule), wire, "{wire}");
            assert_eq!(
                serde_json::to_value(rule).expect("serialize online rule"),
                json!(wire),
                "{wire} 的 serde 线值必须与页面/状态一致"
            );
        }
        for (wire, mode) in LYRICS_LOCAL_MODE_VALUES {
            assert_eq!(
                apply_lyrics_set(&mut config, "lyrics_local_mode", &json!(wire)),
                Ok(()),
                "{wire}"
            );
            assert_eq!(config.lyrics.local.mode, mode, "{wire}");
            assert_eq!(lyrics_local_mode_str(mode), wire, "{wire}");
            assert_eq!(
                serde_json::to_value(mode).expect("serialize local mode"),
                json!(wire),
                "{wire} 的 serde 线值必须与页面/状态一致"
            );
        }
        // v15 重试预算：0..=10 每个整数原样往返；字符串整数 / 值为整数的浮点沿用本页整型协议。
        for budget in 0..=LYRICS_RETRY_BUDGET_MAX {
            assert_eq!(
                apply_lyrics_set(&mut config, "lyrics_retry_budget", &json!(budget)),
                Ok(())
            );
            assert_eq!(config.lyrics.retry_budget, budget);
        }
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_retry_budget", &json!("8")),
            Ok(())
        );
        assert_eq!(config.lyrics.retry_budget, 8);
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_retry_budget", &json!(9.0)),
            Ok(())
        );
        assert_eq!(config.lyrics.retry_budget, 9);
        assert_eq!(apply_lyrics_set(&mut config, "lyrics_retry_budget", &json!(0)), Ok(()));
        // v15 来源开关：写回统一归一化为 netease,qq,kugou,soda 稳定顺序（与点击/原始顺序无关），
        // 去重并丢弃未知来源 ID。
        config.lyrics.sources.enabled = vec![
            "soda".to_string(),
            "QQ".to_string(),
            "kugou".to_string(),
            "netease".to_string(),
            "qq".to_string(),
            "unknown".to_string(),
        ];
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_source_kugou", &json!(true)),
            Ok(())
        );
        assert_eq!(
            config.lyrics.sources.enabled,
            vec![
                "netease".to_string(),
                "qq".to_string(),
                "kugou".to_string(),
                "soda".to_string()
            ],
            "来源启用列表必须固定为 netease,qq,kugou,soda 并去重/丢弃未知项"
        );
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_source_netease", &json!(false)),
            Ok(())
        );
        assert_eq!(
            config.lyrics.sources.enabled,
            vec!["qq".to_string(), "kugou".to_string(), "soda".to_string()]
        );
        assert_eq!(apply_lyrics_set(&mut config, "lyrics_source_qq", &json!(0)), Ok(()));
        assert_eq!(
            config.lyrics.sources.enabled,
            vec!["kugou".to_string(), "soda".to_string()]
        );
        // v15 来源优先级：逗号分隔、trim/小写/去重/只保留合法 ID；空串清空。
        assert_eq!(
            apply_lyrics_set(
                &mut config,
                "lyrics_source_priority",
                &json!(" Soda , QQ, bogus, kugou, , qq, netease ")
            ),
            Ok(())
        );
        assert_eq!(
            config.lyrics.sources.priority,
            vec![
                "soda".to_string(),
                "qq".to_string(),
                "kugou".to_string(),
                "netease".to_string()
            ]
        );
        assert_eq!(
            format_lyrics_source_priority(&config.lyrics.sources.priority),
            "soda,qq,kugou,netease"
        );
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_source_priority", &json!("")),
            Ok(())
        );
        assert!(config.lyrics.sources.priority.is_empty());
        // v15 本地目录：按换行/分号拆分、trim/去空/去重，不校验目录是否存在；空串清空。
        assert_eq!(
            apply_lyrics_set(
                &mut config,
                "lyrics_local_directories",
                &json!("  D:\\Lyrics ; E:\\More\\Lyrics\n\n D:\\Lyrics \r\n F:\\NotExist ")
            ),
            Ok(())
        );
        assert_eq!(
            config.lyrics.local.directories,
            vec![
                "D:\\Lyrics".to_string(),
                "E:\\More\\Lyrics".to_string(),
                "F:\\NotExist".to_string()
            ]
        );
        assert_eq!(
            format_lyrics_local_directories(&config.lyrics.local.directories),
            "D:\\Lyrics\nE:\\More\\Lyrics\nF:\\NotExist"
        );
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_local_directories", &json!("")),
            Ok(())
        );
        assert!(config.lyrics.local.directories.is_empty());

        // 混合一组自定义值后做持久化往返（配置序列化 → 反序列化仍是同一份）。
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_conversion", &json!("traditional")),
            Ok(())
        );
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_alignment", &json!("center")),
            Ok(())
        );
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_lit_color", &json!("warm-gold")),
            Ok(())
        );
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_rest_color", &json!("mint")),
            Ok(())
        );
        assert_eq!(apply_lyrics_set(&mut config, "lyrics_lit_opacity", &json!(70)), Ok(()));
        assert_eq!(apply_lyrics_set(&mut config, "lyrics_rest_opacity", &json!(60)), Ok(()));
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_feather_percent", &json!(25)),
            Ok(())
        );
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_source_kugou", &json!(true)),
            Ok(())
        );
        assert_eq!(apply_lyrics_set(&mut config, "lyrics_source_qq", &json!(true)), Ok(()));
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_source_soda", &json!(true)),
            Ok(())
        );
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_source_netease", &json!(false)),
            Ok(())
        );
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_prefer_word_by_word", &json!(false)),
            Ok(())
        );
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_online_rule", &json!("parallel_ordered")),
            Ok(())
        );
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_source_priority", &json!("soda, qq")),
            Ok(())
        );
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_pipeline_v2", &json!(false)),
            Ok(())
        );
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_local_directories", &json!("D:\\Lyrics\nE:\\More")),
            Ok(())
        );
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_local_mode", &json!("first")),
            Ok(())
        );
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_bilingual_coexist", &json!(false)),
            Ok(())
        );
        assert_eq!(apply_lyrics_set(&mut config, "lyrics_retry_budget", &json!(7)), Ok(()));
        assert_eq!(config.lyrics.karaoke.feather_percent, 20, "25 并列 20/30 → 较小档 20");
        assert_eq!(config.lyrics.conversion, ConversionMode::Traditional);
        assert_eq!(config.lyrics.layout.alignment, LyricAlignment::Center);
        assert_eq!(config.lyrics.karaoke.lit_color, LyricColorPreset::WarmGold);
        assert_eq!(config.lyrics.karaoke.rest_color, LyricColorPreset::Mint);
        assert_eq!(config.lyrics.karaoke.lit_opacity, 70);
        assert_eq!(config.lyrics.karaoke.rest_opacity, 60);
        assert_eq!(
            config.lyrics.sources.enabled,
            vec!["qq".to_string(), "kugou".to_string(), "soda".to_string()]
        );
        assert!(!config.lyrics.sources.prefer_word_by_word);
        assert_eq!(config.lyrics.sources.online_rule, LyricsOnlineRule::ParallelOrdered);
        assert_eq!(
            config.lyrics.sources.priority,
            vec!["soda".to_string(), "qq".to_string()]
        );
        assert!(!config.lyrics.pipeline_v2);
        assert_eq!(
            config.lyrics.local.directories,
            vec!["D:\\Lyrics".to_string(), "E:\\More".to_string()]
        );
        assert_eq!(config.lyrics.local.mode, LyricsLocalMode::First);
        assert!(!config.lyrics.bilingual.keep_translation_with_romanization);
        assert_eq!(config.lyrics.retry_budget, 7);

        let saved = serde_json::to_string(&config).expect("serialize");
        for needle in [
            "\"conversion\":\"traditional\"",
            "\"alignment\":\"center\"",
            "\"lit_color\":\"warm-gold\"",
            "\"rest_color\":\"mint\"",
            "\"lit_opacity\":70",
            "\"rest_opacity\":60",
            "\"feather_percent\":20",
            "\"enabled\":[\"qq\",\"kugou\",\"soda\"]",
            "\"online_rule\":\"parallel_ordered\"",
            "\"prefer_word_by_word\":false",
            "\"priority\":[\"soda\",\"qq\"]",
            "\"pipeline_v2\":false",
            "\"retry_budget\":7",
            "\"keep_translation_with_romanization\":false",
            "\"mode\":\"first\"",
        ] {
            assert!(saved.contains(needle), "wire value missing {needle}: {saved}");
        }
        let loaded: meowody_core::Config = serde_json::from_str(&saved).expect("deserialize");
        assert_eq!(loaded, config);
    }

    #[test]
    fn lyrics_color_presets_cover_twelve_values_and_roundtrip() {
        use serde_json::json;
        // 与 core `LyricColorPreset` 约定的完整 12 色（页面 swatch 与 state 共用同一字符串）。
        let expected = [
            ("white", LyricColorPreset::White),
            ("warm-gold", LyricColorPreset::WarmGold),
            ("sky-blue", LyricColorPreset::SkyBlue),
            ("rose", LyricColorPreset::Rose),
            ("mint", LyricColorPreset::Mint),
            ("black", LyricColorPreset::Black),
            ("warm-orange", LyricColorPreset::WarmOrange),
            ("coral", LyricColorPreset::Coral),
            ("lavender", LyricColorPreset::Lavender),
            ("lime", LyricColorPreset::Lime),
            ("cream", LyricColorPreset::Cream),
            ("mist-blue", LyricColorPreset::MistBlue),
        ];
        assert_eq!(LyricColorPreset::ALL.len(), expected.len(), "颜色预设应为 12 色");
        assert_eq!(
            LyricColorPreset::ALL.to_vec(),
            expected.iter().map(|(_, preset)| *preset).collect::<Vec<_>>(),
            "LyricColorPreset::ALL 必须覆盖 12 色（供 HTML swatch 与 state 共用）"
        );
        let mut config = meowody_core::Config::default();
        for (wire, preset) in expected {
            assert_eq!(LyricColorPreset::parse(wire), Some(preset), "parse({wire})");
            assert_eq!(preset.as_str(), wire, "as_str roundtrip for {wire}");
            for key in ["lyrics_lit_color", "lyrics_rest_color"] {
                assert_eq!(apply_lyrics_set(&mut config, key, &json!(wire)), Ok(()), "{key}={wire}");
                let actual = if key == "lyrics_lit_color" {
                    config.lyrics.karaoke.lit_color
                } else {
                    config.lyrics.karaoke.rest_color
                };
                assert_eq!(actual, preset, "{key}={wire}");
            }
            let saved = serde_json::to_string(&config).expect("serialize");
            assert!(
                saved.contains(&format!("\"{wire}\"")),
                "wire value missing {wire}: {saved}"
            );
            let loaded: meowody_core::Config = serde_json::from_str(&saved).expect("deserialize");
            assert_eq!(loaded, config, "roundtrip {wire}");
        }
        // 拼错的颜色名仍按 unknown_value 拒绝且不改配置。
        let before = config.clone();
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_lit_color", &json!("warmorange")),
            Err("unknown_value")
        );
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_rest_color", &json!("mist_blue")),
            Err("unknown_value")
        );
        assert_eq!(config, before);
    }

    #[test]
    fn lyrics_feather_percent_snaps_to_nearest_step_with_ties_low() {
        use serde_json::json;
        // (请求, 期望)：全档位、档间边界、并列（25 → 20、40 → 30）与越界夹取（0 / 50）。
        let table = [
            (i64::MIN, 0),
            (-999, 0),
            (-1, 0),
            (0, 0),
            (1, 0),
            (2, 0),
            (3, 5),
            (4, 5),
            (5, 5),
            (6, 5),
            (7, 5),
            (8, 10),
            (9, 10),
            (10, 10),
            (11, 10),
            (12, 10),
            (13, 15),
            (14, 15),
            (15, 15),
            (16, 15),
            (17, 15),
            (18, 20),
            (19, 20),
            (20, 20),
            (21, 20),
            (22, 20),
            (23, 20),
            (24, 20),
            (25, 20), // 并列 20/30 → 较小档 20
            (26, 30),
            (27, 30),
            (28, 30),
            (29, 30),
            (30, 30),
            (31, 30),
            (32, 30),
            (35, 30),
            (39, 30),
            (40, 30), // 并列 30/50 → 较小档 30
            (41, 50),
            (45, 50),
            (49, 50),
            (50, 50),
            (51, 50),
            (999, 50),
            (i64::MAX, 50),
        ];
        for (requested, expected) in table {
            assert_eq!(
                snap_lyrics_feather_percent(requested),
                expected,
                "snap_lyrics_feather_percent({requested})"
            );
        }
        // 合法档位自身是不动点。
        for step in LYRICS_FEATHER_STEPS {
            assert_eq!(snap_lyrics_feather_percent(i64::from(step)), step);
        }
        // set 层：整数走吸附（越界夹取不算坏值），非整数拒绝。
        let mut config = meowody_core::Config::default();
        for (requested, expected) in [(-20i64, 0u8), (7, 5), (8, 10), (25, 20), (40, 30), (999, 50)] {
            assert_eq!(
                apply_lyrics_set(&mut config, "lyrics_feather_percent", &json!(requested)),
                Ok(()),
                "{requested}"
            );
            assert_eq!(config.lyrics.karaoke.feather_percent, expected, "{requested}");
        }
        let before = config.clone();
        for raw in [
            json!(2.5),
            json!(7.5),
            json!(12.5),
            json!(true),
            json!("abc"),
            json!(null),
            json!([5]),
            json!({"v": 5}),
        ] {
            assert_eq!(
                apply_lyrics_set(&mut config, "lyrics_feather_percent", &raw),
                Err("not_an_integer"),
                "raw={raw}"
            );
        }
        assert_eq!(config, before, "非整数拒绝后配置不变");
    }

    #[test]
    fn lyrics_opacity_accepts_levels_only() {
        use serde_json::json;
        assert_eq!(LYRICS_OPACITY_LEVELS, [30, 50, 60, 70, 80, 90, 100]);
        let mut config = meowody_core::Config::default();
        // 合法档位：只接受集合内的 7 个整数（批次 8 解耦：绝对百分比）。
        for level in LYRICS_OPACITY_LEVELS {
            for key in ["lyrics_lit_opacity", "lyrics_rest_opacity"] {
                assert_eq!(
                    apply_lyrics_set(&mut config, key, &json!(level)),
                    Ok(()),
                    "{key}={level}"
                );
                let actual = if key == "lyrics_lit_opacity" {
                    config.lyrics.karaoke.lit_opacity
                } else {
                    config.lyrics.karaoke.rest_opacity
                };
                assert_eq!(actual, level, "{key}={level}");
            }
        }
        // 批次 8 解耦：旧的「跟随主题」档（null / "theme"）不再合法 → not_an_integer。
        let before_theme = config.clone();
        for raw in [json!(null), json!("theme"), json!(" Theme ")] {
            for key in ["lyrics_lit_opacity", "lyrics_rest_opacity"] {
                assert_eq!(
                    apply_lyrics_set(&mut config, key, &raw),
                    Err("not_an_integer"),
                    "{key}={raw}"
                );
            }
        }
        assert_eq!(config, before_theme, "旧「跟随主题」请求不得改写原值");
        // 整数但不在档位内：不夹取，返回 not_a_level 且原值不变。
        assert_eq!(apply_lyrics_set(&mut config, "lyrics_lit_opacity", &json!(70)), Ok(()));
        assert_eq!(apply_lyrics_set(&mut config, "lyrics_rest_opacity", &json!(50)), Ok(()));
        let before = config.clone();
        for raw in [
            json!(0),
            json!(1),
            json!(20),
            json!(25),
            json!(40),
            json!(55),
            json!(75),
            json!(95),
            json!(99),
            json!(101),
            json!(255),
            json!(-10),
            json!(1000),
        ] {
            for key in ["lyrics_lit_opacity", "lyrics_rest_opacity"] {
                assert_eq!(
                    apply_lyrics_set(&mut config, key, &raw),
                    Err("not_a_level"),
                    "{key}={raw}"
                );
            }
        }
        assert_eq!(config, before, "not_a_level 不得改写或夹取原值");
        // 非整数：not_an_integer。
        for raw in [
            json!(50.5),
            json!(55.5),
            json!(true),
            json!(false),
            json!("abc"),
            json!(""),
            json!([]),
            json!({}),
        ] {
            for key in ["lyrics_lit_opacity", "lyrics_rest_opacity"] {
                assert_eq!(
                    apply_lyrics_set(&mut config, key, &raw),
                    Err("not_an_integer"),
                    "{key}={raw}"
                );
            }
        }
        assert_eq!(config, before);
        // 整数字符串沿用协议（"70" → 70）。
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_lit_opacity", &json!("70")),
            Ok(())
        );
        assert_eq!(config.lyrics.karaoke.lit_opacity, 70);
    }

    #[test]
    fn apply_lyrics_set_rejects_bad_values_without_touching_config() {
        use serde_json::json;
        let mut config = meowody_core::Config::default();
        // 先把歌词页设成一组非默认值，确保「拒绝后保持原值」不是碰巧等于默认值。
        let setup = [
            ("lyrics_enabled", json!(false)),
            ("lyrics_offline", json!(true)),
            ("lyrics_conversion", json!("traditional")),
            ("lyrics_filter_credits", json!(false)),
            ("lyrics_filter_placeholders", json!(false)),
            ("lyrics_hide_kana", json!(false)),
            ("lyrics_hide_brackets", json!(true)),
            ("lyrics_cache_no_lyrics", json!(false)),
            ("lyrics_karaoke_enabled", json!(false)),
            ("lyrics_feather_percent", json!(30)),
            ("lyrics_lit_color", json!("warm-gold")),
            ("lyrics_rest_color", json!("sky-blue")),
            ("lyrics_lit_opacity", json!(70)),
            ("lyrics_rest_opacity", json!(100)),
            ("lyrics_alignment", json!("right")),
            ("lyrics_center_last_only", json!(true)),
            ("lyrics_animate_centering", json!(false)),
            ("lyrics_source_netease", json!(false)),
            ("lyrics_source_kugou", json!(true)),
            ("lyrics_source_soda", json!(true)),
            ("lyrics_prefer_word_by_word", json!(false)),
            ("lyrics_online_rule", json!("sequential")),
            ("lyrics_source_priority", json!("soda,qq")),
            ("lyrics_pipeline_v2", json!(false)),
            ("lyrics_local_directories", json!("D:\\Lyrics")),
            ("lyrics_local_mode", json!("first")),
            ("lyrics_bilingual_coexist", json!(false)),
            ("lyrics_retry_budget", json!(7)),
        ];
        for (key, raw) in &setup {
            assert_eq!(apply_lyrics_set(&mut config, key, raw), Ok(()), "{key}={raw}");
        }
        let before = config.clone();
        let cases = [
            ("lyrics_enabled", json!("false"), "not_a_bool"),
            ("lyrics_enabled", json!(null), "not_a_bool"),
            ("lyrics_offline", json!([]), "not_a_bool"),
            ("lyrics_filter_credits", json!("true"), "not_a_bool"),
            ("lyrics_filter_placeholders", json!({}), "not_a_bool"),
            ("lyrics_hide_kana", json!(null), "not_a_bool"),
            ("lyrics_hide_brackets", json!("no"), "not_a_bool"),
            ("lyrics_cache_no_lyrics", json!([0]), "not_a_bool"),
            ("lyrics_karaoke_enabled", json!("on"), "not_a_bool"),
            ("lyrics_center_last_only", json!(null), "not_a_bool"),
            ("lyrics_animate_centering", json!("yes"), "not_a_bool"),
            ("lyrics_conversion", json!("mandarin"), "unknown_value"),
            ("lyrics_conversion", json!(1), "not_a_string"),
            ("lyrics_conversion", json!(null), "not_a_string"),
            ("lyrics_conversion", json!(true), "not_a_string"),
            ("lyrics_alignment", json!("justify"), "unknown_value"),
            ("lyrics_alignment", json!(2), "not_a_string"),
            ("lyrics_alignment", json!(null), "not_a_string"),
            ("lyrics_lit_color", json!("rainbow"), "unknown_value"),
            ("lyrics_lit_color", json!(3), "not_a_string"),
            ("lyrics_lit_color", json!(null), "not_a_string"),
            ("lyrics_rest_color", json!("gold"), "unknown_value"),
            ("lyrics_rest_color", json!(false), "not_a_string"),
            ("lyrics_lit_opacity", json!(75), "not_a_level"),
            ("lyrics_lit_opacity", json!("bright"), "not_an_integer"),
            ("lyrics_lit_opacity", json!(true), "not_an_integer"),
            ("lyrics_lit_opacity", json!(50.5), "not_an_integer"),
            ("lyrics_rest_opacity", json!(0), "not_a_level"),
            ("lyrics_rest_opacity", json!(101), "not_a_level"),
            ("lyrics_rest_opacity", json!(-1), "not_a_level"),
            ("lyrics_rest_opacity", json!([100]), "not_an_integer"),
            ("lyrics_feather_percent", json!(7.5), "not_an_integer"),
            ("lyrics_feather_percent", json!("wide"), "not_an_integer"),
            ("lyrics_feather_percent", json!(null), "not_an_integer"),
            ("lyrics_feather_percent", json!(true), "not_an_integer"),
            // v15 新键：类型错误 / 未知枚举 / 越界数值都必须拒绝且不改配置。
            ("lyrics_source_netease", json!("true"), "not_a_bool"),
            ("lyrics_source_qq", json!(null), "not_a_bool"),
            ("lyrics_source_kugou", json!([1]), "not_a_bool"),
            ("lyrics_source_soda", json!({}), "not_a_bool"),
            ("lyrics_prefer_word_by_word", json!("yes"), "not_a_bool"),
            ("lyrics_prefer_word_by_word", json!(null), "not_a_bool"),
            ("lyrics_pipeline_v2", json!("off"), "not_a_bool"),
            ("lyrics_pipeline_v2", json!([]), "not_a_bool"),
            ("lyrics_bilingual_coexist", json!("no"), "not_a_bool"),
            ("lyrics_bilingual_coexist", json!(null), "not_a_bool"),
            ("lyrics_online_rule", json!("fastest"), "unknown_value"),
            ("lyrics_online_rule", json!("Default"), "unknown_value"),
            ("lyrics_online_rule", json!("parallel-first"), "unknown_value"),
            ("lyrics_online_rule", json!(1), "not_a_string"),
            ("lyrics_online_rule", json!(null), "not_a_string"),
            ("lyrics_online_rule", json!(true), "not_a_string"),
            ("lyrics_local_mode", json!("always"), "unknown_value"),
            ("lyrics_local_mode", json!(""), "unknown_value"),
            ("lyrics_local_mode", json!("FallbackOnly"), "unknown_value"),
            ("lyrics_local_mode", json!(true), "not_a_string"),
            ("lyrics_local_mode", json!(null), "not_a_string"),
            ("lyrics_source_priority", json!(1), "not_a_string"),
            ("lyrics_source_priority", json!(null), "not_a_string"),
            ("lyrics_source_priority", json!(["qq"]), "not_a_string"),
            ("lyrics_local_directories", json!([]), "not_a_string"),
            ("lyrics_local_directories", json!(true), "not_a_string"),
            ("lyrics_local_directories", json!(null), "not_a_string"),
            ("lyrics_retry_budget", json!(11), "not_a_level"),
            ("lyrics_retry_budget", json!(255), "not_a_level"),
            ("lyrics_retry_budget", json!(-1), "not_a_level"),
            ("lyrics_retry_budget", json!(5.5), "not_an_integer"),
            ("lyrics_retry_budget", json!("five"), "not_an_integer"),
            ("lyrics_retry_budget", json!(true), "not_an_integer"),
            ("lyrics_retry_budget", json!(null), "not_an_integer"),
            ("lyrics_retry_budget", json!([5]), "not_an_integer"),
            ("lyrics_unknown_knob", json!(1), "unknown_key"),
            ("lyrics_", json!(1), "unknown_key"),
            ("lyrics_foo_bar", json!("x"), "unknown_key"),
        ];
        for (key, raw, expected) in cases {
            assert_eq!(apply_lyrics_set(&mut config, key, &raw), Err(expected), "{key}={raw}");
            assert_eq!(config, before, "rejected {key}={raw} must not touch config");
        }
    }

    #[test]
    fn state_json_exposes_lyrics_page_fields() {
        use serde_json::json;
        let meta = Meta {
            hwnd: 0,
            created: Instant::now(),
            runtime_version: "test".to_string(),
            debug_port: None,
            theme_dark: true,
        };
        let all_keys = [
            "lyrics_enabled",
            "lyrics_offline",
            "lyrics_conversion",
            "lyrics_filter_credits",
            "lyrics_filter_placeholders",
            "lyrics_hide_kana",
            "lyrics_hide_brackets",
            "lyrics_cache_no_lyrics",
            "lyrics_karaoke_enabled",
            "lyrics_feather_percent",
            "lyrics_lit_color",
            "lyrics_rest_color",
            "lyrics_lit_opacity",
            "lyrics_rest_opacity",
            "lyrics_alignment",
            "lyrics_center_last_only",
            "lyrics_animate_centering",
            "lyrics_source_netease",
            "lyrics_source_qq",
            "lyrics_source_kugou",
            "lyrics_source_soda",
            "lyrics_prefer_word_by_word",
            "lyrics_online_rule",
            "lyrics_source_priority",
            "lyrics_pipeline_v2",
            "lyrics_local_directories",
            "lyrics_local_mode",
            "lyrics_bilingual_coexist",
            "lyrics_retry_budget",
        ];

        // 默认值。
        let defaults = meowody_core::Config::default();
        let value: serde_json::Value = serde_json::from_str(&build_state_json(
            &defaults,
            &meta,
            true,
            false,
            &SaveState::Saved,
            "ready",
        ))
        .expect("valid json");
        let c = &value["config"];
        assert_eq!(c["lyrics_enabled"], true);
        assert_eq!(c["lyrics_offline"], false);
        assert_eq!(c["lyrics_conversion"], "none");
        assert_eq!(c["lyrics_filter_credits"], true);
        assert_eq!(c["lyrics_filter_placeholders"], true);
        assert_eq!(c["lyrics_hide_kana"], true);
        assert_eq!(c["lyrics_hide_brackets"], false);
        assert_eq!(c["lyrics_cache_no_lyrics"], true);
        assert_eq!(c["lyrics_karaoke_enabled"], true);
        assert_eq!(c["lyrics_feather_percent"], 10);
        assert_eq!(c["lyrics_lit_color"], "white");
        assert_eq!(c["lyrics_rest_color"], "white");
        assert_eq!(c["lyrics_lit_opacity"], 100);
        assert_eq!(c["lyrics_rest_opacity"], 80);
        assert_eq!(c["lyrics_alignment"], "left");
        assert_eq!(c["lyrics_center_last_only"], false);
        assert_eq!(c["lyrics_animate_centering"], true);
        // v15 默认：网易云 + QQ 开，酷狗/汽水默认关；规则默认 / 优先级空 / 管线开 /
        // 本地目录空 / 本地库仅兜底 / 译文音译并存开 / 重试预算 0（默认上限 10 次）。
        assert_eq!(c["lyrics_source_netease"], true);
        assert_eq!(c["lyrics_source_qq"], true);
        assert_eq!(c["lyrics_source_kugou"], false);
        assert_eq!(c["lyrics_source_soda"], false);
        assert_eq!(c["lyrics_prefer_word_by_word"], true);
        assert_eq!(c["lyrics_online_rule"], "default");
        assert_eq!(c["lyrics_source_priority"], "");
        assert_eq!(c["lyrics_pipeline_v2"], true);
        assert_eq!(c["lyrics_local_directories"], "");
        assert_eq!(c["lyrics_local_mode"], "fallback_only");
        assert_eq!(c["lyrics_bilingual_coexist"], true);
        assert_eq!(c["lyrics_retry_budget"], 0);
        let config_obj = c.as_object().expect("config object");
        for key in all_keys {
            assert!(config_obj.contains_key(key), "state.config missing lyrics key {key}");
        }
        let mut lyrics_keys: Vec<&str> = config_obj
            .keys()
            .filter(|key| key.starts_with("lyrics_"))
            .map(String::as_str)
            .collect();
        lyrics_keys.sort_unstable();
        let mut expected_keys = all_keys.to_vec();
        expected_keys.sort_unstable();
        assert_eq!(
            lyrics_keys, expected_keys,
            "state.config 的 lyrics_* 键必须与歌词页契约一一对应"
        );

        // 自定义值：经 apply_lyrics_set 写入后 state 如实回传。
        let mut config = meowody_core::Config::default();
        let custom = [
            ("lyrics_enabled", json!(false)),
            ("lyrics_offline", json!(true)),
            ("lyrics_conversion", json!("simplified")),
            ("lyrics_filter_credits", json!(false)),
            ("lyrics_filter_placeholders", json!(false)),
            ("lyrics_hide_kana", json!(false)),
            ("lyrics_hide_brackets", json!(true)),
            ("lyrics_cache_no_lyrics", json!(false)),
            ("lyrics_karaoke_enabled", json!(false)),
            ("lyrics_feather_percent", json!(30)),
            ("lyrics_lit_color", json!("warm-gold")),
            ("lyrics_rest_color", json!("sky-blue")),
            ("lyrics_lit_opacity", json!(70)),
            ("lyrics_rest_opacity", json!(100)),
            ("lyrics_alignment", json!("right")),
            ("lyrics_center_last_only", json!(true)),
            ("lyrics_animate_centering", json!(false)),
            ("lyrics_source_netease", json!(false)),
            ("lyrics_source_kugou", json!(true)),
            ("lyrics_source_soda", json!(true)),
            ("lyrics_prefer_word_by_word", json!(false)),
            ("lyrics_online_rule", json!("sequential")),
            ("lyrics_source_priority", json!("soda, kugou, qq")),
            ("lyrics_pipeline_v2", json!(false)),
            (
                "lyrics_local_directories",
                json!("  D:\\Lyrics ; E:\\More\r\nD:\\Lyrics\n"),
            ),
            ("lyrics_local_mode", json!("first")),
            ("lyrics_bilingual_coexist", json!(false)),
            ("lyrics_retry_budget", json!(7)),
        ];
        for (key, raw) in &custom {
            assert_eq!(apply_lyrics_set(&mut config, key, raw), Ok(()), "{key}={raw}");
        }
        let value: serde_json::Value = serde_json::from_str(&build_state_json(
            &config,
            &meta,
            true,
            false,
            &SaveState::Saved,
            "apply",
        ))
        .expect("valid json");
        let c = &value["config"];
        assert_eq!(c["lyrics_enabled"], false);
        assert_eq!(c["lyrics_offline"], true);
        assert_eq!(c["lyrics_conversion"], "simplified");
        assert_eq!(c["lyrics_filter_credits"], false);
        assert_eq!(c["lyrics_filter_placeholders"], false);
        assert_eq!(c["lyrics_hide_kana"], false);
        assert_eq!(c["lyrics_hide_brackets"], true);
        assert_eq!(c["lyrics_cache_no_lyrics"], false);
        assert_eq!(c["lyrics_karaoke_enabled"], false);
        assert_eq!(c["lyrics_feather_percent"], 30);
        assert_eq!(c["lyrics_lit_color"], "warm-gold");
        assert_eq!(c["lyrics_rest_color"], "sky-blue");
        assert_eq!(c["lyrics_lit_opacity"], 70);
        assert_eq!(c["lyrics_rest_opacity"], 100);
        assert_eq!(c["lyrics_alignment"], "right");
        assert_eq!(c["lyrics_center_last_only"], true);
        assert_eq!(c["lyrics_animate_centering"], false);
        // v15 自定义值：state 按归一化规则回读（来源固定顺序 / 优先级归一化文本 / 本地目录每行一个）。
        assert_eq!(c["lyrics_source_netease"], false);
        assert_eq!(c["lyrics_source_qq"], true);
        assert_eq!(c["lyrics_source_kugou"], true);
        assert_eq!(c["lyrics_source_soda"], true);
        assert_eq!(c["lyrics_prefer_word_by_word"], false);
        assert_eq!(c["lyrics_online_rule"], "sequential");
        assert_eq!(c["lyrics_source_priority"], "soda,kugou,qq");
        assert_eq!(c["lyrics_pipeline_v2"], false);
        assert_eq!(c["lyrics_local_directories"], "D:\\Lyrics\nE:\\More");
        assert_eq!(c["lyrics_local_mode"], "first");
        assert_eq!(c["lyrics_bilingual_coexist"], false);
        assert_eq!(c["lyrics_retry_budget"], 7);
    }

    /// P1：effective JSON 语义 —— `center_last_only` 不再改变主轴对齐，只在交叉轴（两行间）居中。
    ///
    /// 左 / 右对齐下：`effective.lyrics.align` 保持用户设置（旧实现会把末句当 `center` 计算），
    /// `center_last_only` 仍为 true，只有派生标记 `center_last_cross` 为 true；
    /// 显式选 Center 时主轴本来就居中，`center_last_cross` 为 false。
    #[test]
    fn p1_effective_lyrics_keeps_main_axis_for_center_last_only() {
        let meta = Meta {
            hwnd: 0,
            created: Instant::now(),
            runtime_version: "test".to_string(),
            debug_port: None,
            theme_dark: true,
        };
        for (alignment, align_str, cross) in [
            (LyricAlignment::Left, "left", true),
            (LyricAlignment::Right, "right", true),
            (LyricAlignment::Center, "center", false),
        ] {
            let mut config = meowody_core::Config::default();
            config.lyrics.layout.alignment = alignment;
            config.lyrics.layout.center_last_only = true;
            let value: serde_json::Value = serde_json::from_str(&build_state_json(
                &config,
                &meta,
                true,
                false,
                &SaveState::Saved,
                "apply",
            ))
            .expect("valid json");
            assert_eq!(value["config"]["lyrics_alignment"], align_str);
            assert_eq!(value["config"]["lyrics_center_last_only"], true);
            let ly = &value["effective"]["lyrics"];
            assert_eq!(
                ly["align"], align_str,
                "主轴对齐必须保持用户设置（不再被 center_last_only 改成 center）"
            );
            assert_eq!(ly["center_last_only"], true);
            assert_eq!(
                ly["center_last_cross"], cross,
                "只有左/右对齐下的末句才标记为「两行间交叉轴居中」"
            );
        }
    }

    #[test]
    fn reset_lyrics_page_only_resets_lyrics_page_fields() {
        let mut config = meowody_core::Config::default();
        // 歌词页全部字段改成非默认值。
        config.lyrics.enabled = false;
        config.lyrics.offline = true;
        config.lyrics.conversion = ConversionMode::Traditional;
        config.lyrics.text.filter_credits = false;
        config.lyrics.text.filter_placeholders = false;
        config.lyrics.text.hide_kana_annotations = false;
        config.lyrics.text.hide_bracket_annotations = true;
        config.lyrics.cache_no_lyrics = false;
        config.lyrics.karaoke.enabled = false;
        config.lyrics.karaoke.feather_percent = 50;
        config.lyrics.karaoke.lit_color = LyricColorPreset::WarmGold;
        config.lyrics.karaoke.rest_color = LyricColorPreset::SkyBlue;
        config.lyrics.karaoke.lit_opacity = 70;
        config.lyrics.karaoke.rest_opacity = 30;
        config.lyrics.layout.alignment = LyricAlignment::Right;
        config.lyrics.layout.center_last_only = true;
        config.lyrics.layout.animate_centering = false;
        // v15：来源 / 本地库模式 / 双语 / 重试预算 / v2 管线改成非默认值；本地目录是用户数据。
        config.lyrics.sources.enabled = vec!["qq".to_string(), "kugou".to_string(), "soda".to_string()];
        config.lyrics.sources.priority = vec!["soda".to_string(), "qq".to_string()];
        config.lyrics.sources.online_rule = LyricsOnlineRule::ParallelFirstAvailable;
        config.lyrics.sources.prefer_word_by_word = false;
        config.lyrics.local.directories = vec!["D:\\Lyrics".to_string(), "E:\\More Lyrics".to_string()];
        config.lyrics.local.mode = LyricsLocalMode::First;
        config.lyrics.bilingual.keep_translation_with_romanization = false;
        config.lyrics.retry_budget = 7;
        config.lyrics.pipeline_v2 = false;
        // 非歌词页字段（布局页 / 外观页 / 其它配置）也改成非默认值，复位后必须原样保留。
        config.lyrics.spacing.cover_spectrum_gap_epx = 9;
        config.lyrics.spacing.spectrum_lyrics_gap_epx = 7;
        config.lyrics.spacing.lyric_box_width_epx = 160;
        config.lyrics.spacing.next_line_offset_epx = 5;
        config.lyrics.spacing.cover_margin_epx = 4;
        config.lyrics.spacing.lyric_edge_fade_epx = 40;
        config.lyrics.motion.transition_enabled = false;
        config.lyrics.motion.duration = LyricMotionDuration::Long;
        config.lyrics.hover_time = true;
        config.theme = ThemeMode::Dark;
        config.avoid_icons = false;
        config.background.keep_when_idle = true;
        config.spectrum.enabled = false;
        config.spectrum.style = SpectrumStyle::Dots;
        config.media_bar.cover_glow = false;

        let before = config.clone();
        let mut expected = before.clone();
        expected.lyrics.enabled = true;
        expected.lyrics.offline = false;
        expected.lyrics.conversion = ConversionMode::None;
        expected.lyrics.text = LyricsTextConfig::default();
        expected.lyrics.karaoke = LyricsKaraokeConfig::default();
        expected.lyrics.layout = LyricsLayoutConfig::default();
        expected.lyrics.cache_no_lyrics = true;
        expected.lyrics.motion = LyricsMotionConfig::default();
        expected.lyrics.sources = LyricsSourcesConfig::default();
        expected.lyrics.local.mode = LyricsLocalMode::FallbackOnly;
        expected.lyrics.bilingual = LyricsBilingualConfig::default();
        expected.lyrics.retry_budget = 0;
        expected.lyrics.pipeline_v2 = true;
        // 本地目录不参与复位：expected 沿用 before 的用户目录。
        expected.lyrics.local.directories = before.lyrics.local.directories.clone();

        assert!(reset_lyrics_page(&mut config), "有字段变化 → changed=true");
        assert_eq!(
            config, expected,
            "只复位歌词页字段（含 v2.1 B3 移入的 lyrics.motion 与 v15 的 sources/local.mode/bilingual/retry_budget/pipeline_v2），\
             本地目录 local.directories 保留"
        );
        // 布局页 / 外观页 / 其它配置逐项点名，避免 expected 构造笔误掩盖问题。
        assert_eq!(config.lyrics.spacing, before.lyrics.spacing);
        assert_eq!(config.lyrics.motion, LyricsMotionConfig::default());
        assert!(config.lyrics.hover_time);
        assert_eq!(config.theme, ThemeMode::Dark);
        assert!(!config.avoid_icons);
        assert!(config.background.keep_when_idle);
        assert!(!config.spectrum.enabled);
        assert_eq!(config.spectrum.style, SpectrumStyle::Dots);
        assert_eq!(config.media_bar.scene.as_str(), "stillwater");
        assert!(!config.media_bar.cover_glow, "歌词页复位不得动媒体条光效");
        // 复位后的歌词页字段等于默认值。
        let defaults = LyricsConfig::default();
        assert_eq!(config.lyrics.enabled, defaults.enabled);
        assert_eq!(config.lyrics.offline, defaults.offline);
        assert_eq!(config.lyrics.conversion, defaults.conversion);
        assert_eq!(config.lyrics.text, defaults.text);
        assert_eq!(config.lyrics.karaoke, defaults.karaoke);
        assert_eq!(config.lyrics.layout, defaults.layout);
        assert_eq!(config.lyrics.cache_no_lyrics, defaults.cache_no_lyrics);
        assert_eq!(config.lyrics.karaoke.feather_percent, 10);
        assert_eq!(config.lyrics.layout.alignment, LyricAlignment::Left);
        assert_eq!(config.lyrics.karaoke.lit_opacity, 100);
        assert_eq!(config.lyrics.karaoke.rest_opacity, 80);
        // v15：来源 / 双语 / 管线 / 重试预算 / 本地库模式回默认；用户本地目录原样保留。
        assert_eq!(config.lyrics.sources, defaults.sources);
        assert_eq!(config.lyrics.local.mode, defaults.local.mode);
        assert_eq!(config.lyrics.bilingual, defaults.bilingual);
        assert_eq!(config.lyrics.retry_budget, defaults.retry_budget);
        assert_eq!(config.lyrics.pipeline_v2, defaults.pipeline_v2);
        assert_eq!(
            config.lyrics.local.directories,
            vec!["D:\\Lyrics".to_string(), "E:\\More Lyrics".to_string()],
            "重置歌词页不得清空或改写用户的本地歌词目录"
        );
        assert_eq!(config.lyrics.local.directories, before.lyrics.local.directories);

        // 已是默认值：再复位一次不产生变化。
        let after_reset = config.clone();
        assert!(!reset_lyrics_page(&mut config), "全默认 → changed=false");
        assert_eq!(config, after_reset);
        // 只改非歌词页字段（hover_time）后复位：零变化且不动它。
        config.lyrics.hover_time = false;
        let before_hover = config.clone();
        assert!(!reset_lyrics_page(&mut config));
        assert_eq!(config, before_hover);
        assert!(!config.lyrics.hover_time);
        // 仅剩本地目录非默认时，reset 也不得把它清掉。
        assert_eq!(config.lyrics.local.directories, before.lyrics.local.directories);
    }

    #[test]
    fn web_settings_html_exposes_lyrics_page_markup() {
        // 批次 8：内嵌页面必须带歌词页的开关 / 枚举 / 数值按钮标记，且与 state/set 键一一对应。
        for key in [
            "lyrics_enabled",
            "lyrics_karaoke_enabled",
            "lyrics_animate_centering",
            "lyrics_filter_credits",
            "lyrics_filter_placeholders",
            "lyrics_hide_kana",
            "lyrics_hide_brackets",
            "lyrics_offline",
            "lyrics_cache_no_lyrics",
            "lyrics_center_last_only",
            "lyrics_source_netease",
            "lyrics_source_qq",
            "lyrics_source_kugou",
            "lyrics_source_soda",
            "lyrics_prefer_word_by_word",
            "lyrics_pipeline_v2",
            "lyrics_bilingual_coexist",
        ] {
            assert!(
                WEB_SETTINGS_HTML.contains(&format!("data-key=\"{key}\"")),
                "embedded page missing lyrics switch data-key={key}"
            );
        }
        for alignment in LyricAlignment::ALL {
            assert!(
                WEB_SETTINGS_HTML.contains(&format!("data-lyrics-align=\"{}\"", alignment.as_str())),
                "embedded page missing data-lyrics-align={}",
                alignment.as_str()
            );
        }
        // v2.2 评审 P1-1：过渡带宽度改为「滑块 + 数值」（7 个胶囊按钮已删除），
        // `data-lyrics-feather` 挂在 range input 上并随当前档位同步。
        let feather_anchor = WEB_SETTINGS_HTML
            .find("id=\"lyrics-feather-range\"")
            .expect("embedded page missing lyrics feather range slider");
        let feather_tag_end = feather_anchor
            + WEB_SETTINGS_HTML[feather_anchor..]
                .find('>')
                .expect("过渡带滑块标签未闭合");
        let feather_tag = &WEB_SETTINGS_HTML[feather_anchor..=feather_tag_end];
        assert!(
            feather_tag.contains("type=\"range\"") && feather_tag.contains("data-lyrics-feather=\"10\""),
            "过渡带滑块缺少 type=range / data-lyrics-feather 初始档位：{feather_tag}"
        );
        assert!(
            !WEB_SETTINGS_HTML.contains("button class=\"feather-opt\""),
            "旧的过渡带胶囊按钮应已删除"
        );
        for color in LyricColorPreset::ALL {
            assert!(
                WEB_SETTINGS_HTML.contains(&format!("data-lyrics-color=\"{}\"", color.as_str())),
                "embedded page missing data-lyrics-color={}",
                color.as_str()
            );
        }
        for mode in ConversionMode::ALL {
            assert!(
                WEB_SETTINGS_HTML.contains(&format!("data-lyrics-conversion=\"{}\"", mode.as_str())),
                "embedded page missing data-lyrics-conversion={}",
                mode.as_str()
            );
        }
        for kind in ["lit", "rest"] {
            assert!(
                WEB_SETTINGS_HTML.contains(&format!("data-lyrics-opacity-button=\"{kind}\"")),
                "embedded page missing opacity button data-lyrics-opacity-button={kind}"
            );
            assert!(
                WEB_SETTINGS_HTML.contains(&format!("data-opacity-kind=\"{kind}\"")),
                "embedded page missing opacity option data-opacity-kind={kind}"
            );
        }
        // 批次 8 解耦：颜色无 theme，不透明度无「跟随主题」，只有绝对百分比档。
        for requested in ["100", "90", "80", "70", "60", "50", "30"] {
            assert!(
                WEB_SETTINGS_HTML.contains(&format!("data-lyrics-opacity=\"{requested}\"")),
                "embedded page missing data-lyrics-opacity={requested}"
            );
        }
        assert!(
            WEB_SETTINGS_HTML.contains("id=\"reset-lyrics\""),
            "embedded page missing lyrics reset button"
        );
    }

    // ---- 歌词升级 v15（v2.8.0）：来源与本地歌词的新键 / 状态回读 / 重置 / 页面标记 ------------

    fn lyrics_v15_meta() -> Meta {
        Meta {
            hwnd: 0,
            created: Instant::now(),
            runtime_version: "test".to_string(),
            debug_port: None,
            theme_dark: true,
        }
    }

    fn lyrics_v15_state(config: &meowody_core::Config, reason: &str) -> serde_json::Value {
        serde_json::from_str(&build_state_json(
            config,
            &lyrics_v15_meta(),
            true,
            false,
            &SaveState::Saved,
            reason,
        ))
        .expect("valid json")
    }

    #[test]
    fn lyrics_v15_source_and_rule_controls_roundtrip_and_readback() {
        use serde_json::json;
        let mut config = meowody_core::Config::default();

        // 默认 state 回读：网易云 + QQ 开启，酷狗/汽水默认关，逐字优先开，规则默认，优先级空。
        let value = lyrics_v15_state(&config, "ready");
        let c = &value["config"];
        assert_eq!(c["lyrics_source_netease"], true);
        assert_eq!(c["lyrics_source_qq"], true);
        assert_eq!(c["lyrics_source_kugou"], false);
        assert_eq!(c["lyrics_source_soda"], false);
        assert_eq!(c["lyrics_prefer_word_by_word"], true);
        assert_eq!(c["lyrics_online_rule"], "default");
        assert_eq!(c["lyrics_source_priority"], "");

        // 来源开关：按任意顺序打开酷狗/汽水后，enabled 仍是 netease,qq,kugou,soda 稳定顺序；
        // 关闭 QQ 后剩余项顺序不变。
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_source_soda", &json!(true)),
            Ok(())
        );
        assert_eq!(config.lyrics.sources.enabled, vec!["netease", "qq", "soda"]);
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_source_kugou", &json!(true)),
            Ok(())
        );
        assert_eq!(
            config.lyrics.sources.enabled,
            vec!["netease", "qq", "kugou", "soda"],
            "来源启用列表始终按 netease,qq,kugou,soda 稳定排序"
        );
        assert_eq!(apply_lyrics_set(&mut config, "lyrics_source_qq", &json!(false)), Ok(()));
        assert_eq!(config.lyrics.sources.enabled, vec!["netease", "kugou", "soda"]);
        // 0/1 数字协议沿用 json_to_bool。
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_source_netease", &json!(0)),
            Ok(())
        );
        assert_eq!(apply_lyrics_set(&mut config, "lyrics_source_soda", &json!(1)), Ok(()));
        assert_eq!(config.lyrics.sources.enabled, vec!["kugou", "soda"]);

        // 逐字优先 / 在线规则 / 来源优先级。
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_prefer_word_by_word", &json!(false)),
            Ok(())
        );
        assert!(!config.lyrics.sources.prefer_word_by_word);
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_online_rule", &json!("parallel_first_available")),
            Ok(())
        );
        assert_eq!(
            config.lyrics.sources.online_rule,
            LyricsOnlineRule::ParallelFirstAvailable
        );
        assert_eq!(
            apply_lyrics_set(
                &mut config,
                "lyrics_source_priority",
                &json!("kugou, netease, kugou, bad, soda")
            ),
            Ok(())
        );
        assert_eq!(
            config.lyrics.sources.priority,
            vec!["kugou", "netease", "soda"],
            "优先级保留首次出现顺序，去重、trim、丢弃非法 ID"
        );

        // 状态回读与配置一致。
        let value = lyrics_v15_state(&config, "apply");
        let c = &value["config"];
        assert_eq!(c["lyrics_source_netease"], false);
        assert_eq!(c["lyrics_source_qq"], false);
        assert_eq!(c["lyrics_source_kugou"], true);
        assert_eq!(c["lyrics_source_soda"], true);
        assert_eq!(c["lyrics_prefer_word_by_word"], false);
        assert_eq!(c["lyrics_online_rule"], "parallel_first_available");
        assert_eq!(c["lyrics_source_priority"], "kugou,netease,soda");

        // 非法值拒绝且不改配置。
        let before = config.clone();
        for (key, raw, reason) in [
            ("lyrics_online_rule", json!("bogus"), "unknown_value"),
            ("lyrics_online_rule", json!("DEFAULT"), "unknown_value"),
            ("lyrics_online_rule", json!(3), "not_a_string"),
            ("lyrics_online_rule", json!(null), "not_a_string"),
            ("lyrics_source_priority", json!(true), "not_a_string"),
            ("lyrics_source_priority", json!(["qq"]), "not_a_string"),
            ("lyrics_source_kugou", json!("on"), "not_a_bool"),
            ("lyrics_source_soda", json!(null), "not_a_bool"),
            ("lyrics_source_priority_x", json!("x"), "unknown_key"),
            ("lyrics_prefer_word_by_word", json!(null), "not_a_bool"),
        ] {
            assert_eq!(apply_lyrics_set(&mut config, key, &raw), Err(reason), "{key}={raw}");
            assert_eq!(config, before, "rejected {key}={raw} must not touch config");
        }

        // 空优先级文本 = 清空（回到默认注册顺序）。
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_source_priority", &json!("  , ; ")),
            Ok(())
        );
        assert!(config.lyrics.sources.priority.is_empty());

        // 全部来源关闭后 enabled 为空列表，state 回读四个来源均为 false。
        for key in [
            "lyrics_source_kugou",
            "lyrics_source_soda",
            "lyrics_source_netease",
            "lyrics_source_qq",
        ] {
            assert_eq!(apply_lyrics_set(&mut config, key, &json!(false)), Ok(()), "{key}");
        }
        assert!(config.lyrics.sources.enabled.is_empty());
        let value = lyrics_v15_state(&config, "apply");
        let c = &value["config"];
        assert_eq!(c["lyrics_source_netease"], false);
        assert_eq!(c["lyrics_source_qq"], false);
        assert_eq!(c["lyrics_source_kugou"], false);
        assert_eq!(c["lyrics_source_soda"], false);
    }

    #[test]
    fn lyrics_v15_local_bilingual_pipeline_and_retry_roundtrip_readback() {
        use serde_json::json;
        let mut config = meowody_core::Config::default();

        // 默认 state 回读：v2 管线开、译文音译并存开、本地目录空、本地库仅兜底、重试预算 0。
        let value = lyrics_v15_state(&config, "ready");
        let c = &value["config"];
        assert_eq!(c["lyrics_pipeline_v2"], true);
        assert_eq!(c["lyrics_bilingual_coexist"], true);
        assert_eq!(c["lyrics_local_directories"], "");
        assert_eq!(c["lyrics_local_mode"], "fallback_only");
        assert_eq!(c["lyrics_retry_budget"], 0);

        // v2 管线灰度开关 / 译文+音译并存开关往返。
        for requested in [false, true, false] {
            assert_eq!(
                apply_lyrics_set(&mut config, "lyrics_pipeline_v2", &json!(requested)),
                Ok(())
            );
            assert_eq!(config.lyrics.pipeline_v2, requested);
            assert_eq!(
                apply_lyrics_set(&mut config, "lyrics_bilingual_coexist", &json!(requested)),
                Ok(())
            );
            assert_eq!(config.lyrics.bilingual.keep_translation_with_romanization, requested);
        }

        // 本地目录：换行 / 分号混合拆分，trim、去空、去重；不校验目录是否存在（不存在的路径也原样保存）。
        assert_eq!(
            apply_lyrics_set(
                &mut config,
                "lyrics_local_directories",
                &json!("  D:\\Lyrics ; E:\\Empty Dir\n\n; D:\\Lyrics \r\n  Z:\\不存在\\歌词  ")
            ),
            Ok(())
        );
        assert_eq!(
            config.lyrics.local.directories,
            vec!["D:\\Lyrics", "E:\\Empty Dir", "Z:\\不存在\\歌词"]
        );
        // 回读文本（textarea 每行一个）再用同样规则写回，得到完全相同的目录列表。
        let readback = format_lyrics_local_directories(&config.lyrics.local.directories);
        assert_eq!(readback, "D:\\Lyrics\nE:\\Empty Dir\nZ:\\不存在\\歌词");
        let mut replayed = config.clone();
        assert_eq!(
            apply_lyrics_set(
                &mut replayed,
                "lyrics_local_directories",
                &json!(format_lyrics_local_directories(&config.lyrics.local.directories))
            ),
            Ok(())
        );
        assert_eq!(replayed.lyrics.local.directories, config.lyrics.local.directories);

        // 本地库模式三档往返。
        for (wire, mode) in LYRICS_LOCAL_MODE_VALUES {
            assert_eq!(apply_lyrics_set(&mut config, "lyrics_local_mode", &json!(wire)), Ok(()));
            assert_eq!(config.lyrics.local.mode, mode);
        }
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_local_mode", &json!("first")),
            Ok(())
        );

        // 重试预算：非法值拒绝且不改配置（不夹取，与同页不透明度档位同风格）。
        let before = config.clone();
        for (raw, reason) in [
            (json!(11), "not_a_level"),
            (json!(255), "not_a_level"),
            (json!(-1), "not_a_level"),
            (json!(4.5), "not_an_integer"),
            (json!("many"), "not_an_integer"),
            (json!(null), "not_an_integer"),
            (json!(true), "not_an_integer"),
        ] {
            assert_eq!(
                apply_lyrics_set(&mut config, "lyrics_retry_budget", &raw),
                Err(reason),
                "lyrics_retry_budget={raw}"
            );
            assert_eq!(config, before, "非法重试预算 {raw} 不得改配置");
        }
        // 边界 0 与 10 合法。
        assert_eq!(apply_lyrics_set(&mut config, "lyrics_retry_budget", &json!(10)), Ok(()));
        assert_eq!(config.lyrics.retry_budget, 10);
        assert_eq!(apply_lyrics_set(&mut config, "lyrics_retry_budget", &json!(0)), Ok(()));
        assert_eq!(config.lyrics.retry_budget, 0);
        assert_eq!(apply_lyrics_set(&mut config, "lyrics_retry_budget", &json!(6)), Ok(()));

        // 状态回读（自定义值）。
        let value = lyrics_v15_state(&config, "apply");
        let c = &value["config"];
        assert_eq!(c["lyrics_pipeline_v2"], false);
        assert_eq!(c["lyrics_bilingual_coexist"], false);
        assert_eq!(
            c["lyrics_local_directories"],
            "D:\\Lyrics\nE:\\Empty Dir\nZ:\\不存在\\歌词"
        );
        assert_eq!(c["lyrics_local_mode"], "first");
        assert_eq!(c["lyrics_retry_budget"], 6);

        // 非字符串目录文本 / 未知本地库模式拒绝且不改配置。
        let before = config.clone();
        for (key, raw, reason) in [
            ("lyrics_local_directories", json!(42), "not_a_string"),
            ("lyrics_local_directories", json!(null), "not_a_string"),
            ("lyrics_local_mode", json!("always"), "unknown_value"),
            ("lyrics_local_mode", json!(1), "not_a_string"),
            ("lyrics_bilingual_coexist", json!("yes"), "not_a_bool"),
            ("lyrics_pipeline_v2", json!([]), "not_a_bool"),
        ] {
            assert_eq!(apply_lyrics_set(&mut config, key, &raw), Err(reason), "{key}={raw}");
            assert_eq!(config, before, "rejected {key}={raw} must not touch config");
        }
        // 空目录文本 = 清空本地目录。
        assert_eq!(
            apply_lyrics_set(&mut config, "lyrics_local_directories", &json!("")),
            Ok(())
        );
        assert!(config.lyrics.local.directories.is_empty());
    }

    #[test]
    fn lyrics_v15_reset_lyrics_page_resets_new_fields_but_keeps_local_directories() {
        let mut config = meowody_core::Config::default();
        config.lyrics.sources.enabled = vec!["qq".to_string(), "kugou".to_string(), "soda".to_string()];
        config.lyrics.sources.priority = vec!["soda".to_string(), "qq".to_string()];
        config.lyrics.sources.online_rule = LyricsOnlineRule::ParallelOrdered;
        config.lyrics.sources.prefer_word_by_word = false;
        config.lyrics.local.directories = vec!["D:\\My Lyrics".to_string(), "E:\\共享\\歌词".to_string()];
        config.lyrics.local.mode = LyricsLocalMode::First;
        config.lyrics.bilingual.keep_translation_with_romanization = false;
        config.lyrics.retry_budget = 7;
        config.lyrics.pipeline_v2 = false;
        let dirs_before = config.lyrics.local.directories.clone();

        assert_eq!(apply_page_reset(&mut config, "lyrics"), Some(true));
        // sources / bilingual / pipeline_v2 / retry_budget / local.mode 复位默认。
        assert_eq!(config.lyrics.sources, LyricsSourcesConfig::default());
        assert_eq!(
            config.lyrics.sources.enabled,
            vec!["netease".to_string(), "qq".to_string()]
        );
        assert!(config.lyrics.sources.priority.is_empty());
        assert_eq!(config.lyrics.sources.online_rule, LyricsOnlineRule::Default);
        assert!(config.lyrics.sources.prefer_word_by_word);
        assert_eq!(config.lyrics.local.mode, LyricsLocalMode::FallbackOnly);
        assert_eq!(config.lyrics.bilingual, LyricsBilingualConfig::default());
        assert!(config.lyrics.bilingual.keep_translation_with_romanization);
        assert_eq!(config.lyrics.retry_budget, 0);
        assert!(config.lyrics.pipeline_v2);
        // 本地目录是用户数据：重置歌词页不得清空或改写。
        assert_eq!(config.lyrics.local.directories, dirs_before);
        assert_eq!(
            config.lyrics.local.directories,
            vec!["D:\\My Lyrics".to_string(), "E:\\共享\\歌词".to_string()]
        );
        // 只剩本地目录非默认：再次 reset lyrics 不产生变化（目录不在复位字段集合内）。
        let after_reset = config.clone();
        assert_eq!(apply_page_reset(&mut config, "lyrics"), Some(false));
        assert_eq!(config, after_reset);
        assert_eq!(config.lyrics.local.directories, dirs_before);
    }

    #[test]
    fn lyrics_v15_html_exposes_sources_and_local_lyrics_controls() {
        let html = WEB_SETTINGS_HTML;
        // 区块标题 + 两个默认关的来源标注。
        for needle in [
            "id=\"lyrics-sources-title\"",
            ">来源与本地歌词</h2>",
            "酷狗音乐（默认关）",
            "汽水音乐（默认关）",
            "label-lyrics-source-netease",
            "label-lyrics-source-qq",
            "label-lyrics-source-kugou",
            "label-lyrics-source-soda",
            "label-lyrics-prefer-word-by-word",
            "label-lyrics-pipeline-v2",
            "label-lyrics-bilingual-coexist",
        ] {
            assert!(html.contains(needle), "embedded page missing {needle}");
        }
        // 新增布尔开关：唯一，沿用 data-key（switchInputs → state.config 同名回填 → postLyrics）。
        for key in [
            "lyrics_source_netease",
            "lyrics_source_qq",
            "lyrics_source_kugou",
            "lyrics_source_soda",
            "lyrics_prefer_word_by_word",
            "lyrics_pipeline_v2",
            "lyrics_bilingual_coexist",
        ] {
            assert_eq!(
                html.matches(&format!("type=\"checkbox\" data-key=\"{key}\"")).count(),
                1,
                "embedded page lyrics switch data-key={key} 应恰好 1 个"
            );
        }
        // 两个下拉：按钮 + 标签 + 菜单 + 全部选项，线值与后端枚举一致。
        for id in [
            "lyrics-online-rule-button",
            "lyrics-online-rule-label",
            "lyrics-online-rule-menu",
            "lyrics-local-mode-button",
            "lyrics-local-mode-label",
            "lyrics-local-mode-menu",
        ] {
            assert!(html.contains(&format!("id=\"{id}\"")), "embedded page missing id={id}");
        }
        for (wire, _) in LYRICS_ONLINE_RULE_VALUES {
            assert!(
                html.contains(&format!("data-lyrics-online-rule=\"{wire}\"")),
                "embedded page missing online rule option {wire}"
            );
        }
        for (wire, _) in LYRICS_LOCAL_MODE_VALUES {
            assert!(
                html.contains(&format!("data-lyrics-local-mode=\"{wire}\"")),
                "embedded page missing local mode option {wire}"
            );
        }
        // 文本 / 数字输入：走 data-lyrics-text / data-lyrics-number，不得占用 data-key
        // （否则会被 switchInputs 当成复选框回填）。
        for (hook, key) in [
            ("data-lyrics-text=\"lyrics_source_priority\"", "lyrics_source_priority"),
            (
                "data-lyrics-text=\"lyrics_local_directories\"",
                "lyrics_local_directories",
            ),
            ("data-lyrics-number=\"lyrics_retry_budget\"", "lyrics_retry_budget"),
        ] {
            assert!(html.contains(hook), "embedded page missing input hook {hook}");
            assert!(
                !html.contains(&format!("data-key=\"{key}\"")),
                "非布尔键 {key} 不得使用 data-key"
            );
        }
        for id in [
            "lyrics-source-priority-input",
            "lyrics-local-directories-input",
            "lyrics-retry-budget-input",
        ] {
            assert!(html.contains(&format!("id=\"{id}\"")), "embedded page missing id={id}");
        }
        assert!(
            html.contains("placeholder=\"每行一个目录\""),
            "本地目录输入框需提示每行一个目录"
        );
        // 重试预算 number 输入约束 0–10。
        let retry_anchor = html
            .find("id=\"lyrics-retry-budget-input\"")
            .expect("embedded page missing retry budget input");
        let retry_start = html[..retry_anchor].rfind('<').expect("retry input tag start");
        let retry_end = retry_anchor + html[retry_anchor..].find('>').expect("retry input tag end");
        let retry_tag = &html[retry_start..=retry_end];
        for needle in [
            "type=\"number\"",
            "min=\"0\"",
            "max=\"10\"",
            "step=\"1\"",
            "data-lyrics-number=\"lyrics_retry_budget\"",
        ] {
            assert!(
                retry_tag.contains(needle),
                "retry budget input 缺少 {needle}：{retry_tag}"
            );
        }
        // JS 接线：下拉走 wireLyricsMenu 并返回对应 set 键；文本/数字输入 change 时走 postLyrics；
        // 状态回填在 applyLyrics 中；搜索索引 / 自检快照同步登记新控件。
        for needle in [
            "wireLyricsMenu(lyricsOnlineRuleButton, lyricsOnlineRuleMenu, lyricsOnlineRuleOptions",
            "wireLyricsMenu(lyricsLocalModeButton, lyricsLocalModeMenu, lyricsLocalModeOptions",
            "return ['lyrics_online_rule', opt.getAttribute('data-lyrics-online-rule')]",
            "return ['lyrics_local_mode', opt.getAttribute('data-lyrics-local-mode')]",
            "postLyrics(input.getAttribute('data-lyrics-text'), input.value)",
            "postLyrics(key, parsed)",
            "var LYRICS_ONLINE_RULE_LABELS = ",
            "var LYRICS_LOCAL_MODE_LABELS = ",
            "data-lyrics-online-rule",
            "data-lyrics-local-mode",
            "si('lyrics-source-kugou'",
            "si('lyrics-local-directories'",
            "si('lyrics-online-rule'",
            "si('lyrics-retry-budget'",
            "onlineRuleText:",
            "localModeText:",
            "sourcePriority:",
            "localDirectories:",
            "retryBudget:",
        ] {
            assert!(html.contains(needle), "embedded page missing JS hook {needle}");
        }
        // 自检快照 lyricsSwitchKeys 登记新布尔开关。
        for key in [
            "lyrics_source_netease",
            "lyrics_source_qq",
            "lyrics_source_kugou",
            "lyrics_source_soda",
            "lyrics_prefer_word_by_word",
            "lyrics_pipeline_v2",
            "lyrics_bilingual_coexist",
        ] {
            assert!(html.contains(&format!("'{key}'")), "lyricsSwitchKeys 缺少 {key}");
        }
    }

    // ---- 批次 10：搜索、恢复默认撤销、全量恢复与保存回执 -----------------------------------

    #[test]
    fn batch10_page_reset_all_pages_isolate_unrelated_fields() {
        let mut custom = meowody_core::Config {
            version: meowody_core::config::CONFIG_VERSION,
            visible: false,
            target_device: "DISPLAY\\TEST".to_string(),
            ..Default::default()
        };
        custom.background.coexist_hint_shown = true;
        custom.theme = ThemeMode::Dark;
        custom.avoid_icons = false;
        custom.lyric_cur_epx = 22;
        custom.background.material = BackgroundMaterial::Frosted;
        custom.background.keep_when_idle = true;
        custom.background.base_layer = false;
        custom.spectrum.enabled = false;
        custom.spectrum.style = SpectrumStyle::Dots;
        custom.media_bar.cover_glow = false;
        custom.lyrics.enabled = false;
        custom.lyrics.hover_time = true;
        custom.lyrics.spacing.preset = LyricSpacingPreset::Compact;
        custom.lyrics.motion.duration = LyricMotionDuration::Short;
        custom.hotkeys.enabled = true;
        custom.diagnostics.enabled = false;
        custom.diagnostics.to_log = false;

        assert_eq!(apply_page_reset(&mut custom.clone(), "unknown-page"), None);
        let mut untouched = custom.clone();
        assert_eq!(apply_page_reset(&mut untouched, "unknown-page"), None);
        assert_eq!(untouched, custom, "未知页面不得改任何配置");

        // 外观：媒体条光效（封面柔光）回默认 true + 外观控件默认；不动布局/频谱/歌词文本/内部字段。
        let mut c = custom.clone();
        assert_eq!(apply_page_reset(&mut c, "appearance"), Some(true));
        assert_eq!(c.media_bar, MediaBarConfig::default());
        assert_eq!(c.media_bar.scene.as_str(), "stillwater");
        assert!(c.media_bar.cover_glow);
        assert!(!c.lyrics.hover_time && c.avoid_icons);
        assert_eq!(c.theme, ThemeMode::Auto);
        assert_eq!(c.background.material, BackgroundMaterial::Transparent);
        assert!(!c.background.keep_when_idle);
        assert_eq!(c.lyric_cur_epx, 22, "外观页恢复默认不得动布局页字号");
        assert_eq!(c.lyrics.spacing, custom.lyrics.spacing);
        assert_eq!(c.spectrum, custom.spectrum, "外观页恢复默认不得动频谱页主频谱设置");
        assert!(!c.lyrics.enabled);
        assert_eq!(c.hotkeys, custom.hotkeys);
        assert_eq!(c.diagnostics, custom.diagnostics);
        assert!(!c.visible && c.target_device == "DISPLAY\\TEST" && c.background.coexist_hint_shown);

        // 频谱：只复位 spectrum，不触碰媒体条（光效 / 场景字段）与布局。
        let mut c = custom.clone();
        assert_eq!(apply_page_reset(&mut c, "spectrum"), Some(true));
        assert_eq!(c.spectrum, SpectrumConfig::default());
        assert_eq!(c.media_bar, custom.media_bar, "频谱复位不得篡改媒体条字段");
        assert_eq!(c.lyric_cur_epx, 22);

        // 布局：只复位 lyric_cur_epx + spacing（v2.1 B3 起 motion 归歌词页，不再被布局 reset 改动）。
        let mut c = custom.clone();
        assert_eq!(apply_page_reset(&mut c, "layout"), Some(true));
        assert_eq!(c.lyric_cur_epx, meowody_core::config::LYRIC_CUR_EPX_DEFAULT);
        assert_eq!(c.lyrics.spacing, LyricsSpacingConfig::default());
        assert_eq!(c.lyrics.motion, custom.lyrics.motion, "布局 reset 不得动 lyrics.motion");
        assert_eq!(c.lyrics.karaoke, custom.lyrics.karaoke);
        assert_eq!(c.background, custom.background);

        // 歌词：复位歌词页字段（含移入的 lyrics.motion），不动 spacing / 外观页字段。
        let mut c = custom.clone();
        assert_eq!(apply_page_reset(&mut c, "lyrics"), Some(true));
        assert_eq!(c.lyrics.motion, LyricsMotionConfig::default(), "歌词 reset 复位 motion");
        assert_eq!(c.lyrics.spacing, custom.lyrics.spacing, "歌词 reset 不得动 spacing");
        assert_eq!(c.lyrics.karaoke, custom.lyrics.karaoke);
        assert!(c.lyrics.hover_time);
        assert_eq!(c.background, custom.background);

        // 背景：复位 background 并保留内部 coexist_hint_shown，不动外观 theme。
        let mut c = custom.clone();
        assert_eq!(apply_page_reset(&mut c, "background"), Some(true));
        assert_eq!(c.background.base_layer, BackgroundConfig::default().base_layer);
        assert!(c.background.coexist_hint_shown);
        assert_eq!(c.theme, ThemeMode::Dark);

        // 快捷键 / 诊断。
        let mut c = custom.clone();
        assert_eq!(apply_page_reset(&mut c, "hotkeys"), Some(true));
        assert!(!c.hotkeys.enabled);
        assert!(!c.diagnostics.enabled);
        assert_eq!(apply_page_reset(&mut c, "diagnostics"), Some(true));
        assert!(c.diagnostics.enabled && c.diagnostics.to_log);
        assert!(!c.hotkeys.enabled);

        // 幂等：已是默认时 changed=false。
        assert_eq!(apply_page_reset(&mut c, "hotkeys"), Some(false));
    }

    #[test]
    fn batch10_reset_all_scope_and_undo_merge_preserve_internal_and_new_edits() {
        let mut before = meowody_core::Config {
            visible: false,
            target_device: "DISPLAY\\MONITOR2".to_string(),
            ..Default::default()
        };
        before.background.coexist_hint_shown = true;
        before.hotkeys.enabled = true;
        before.diagnostics.enabled = false;
        before.diagnostics.to_log = false;
        before.media_bar.cover_glow = false;
        before.theme = ThemeMode::Light;
        before.lyric_cur_epx = 23;

        let mut after = before.clone();
        assert!(apply_reset_all(&mut after));
        assert_eq!(after.hotkeys, HotkeysConfig::default());
        assert_eq!(after.diagnostics, DiagnosticsConfig::default());
        assert_eq!(after.media_bar, MediaBarConfig::default());
        assert_eq!(after.theme, ThemeMode::Auto);
        assert_eq!(after.lyric_cur_epx, meowody_core::config::LYRIC_CUR_EPX_DEFAULT);
        assert!(!after.visible, "内部 visible（媒体条显隐）不动");
        assert_eq!(after.target_device, "DISPLAY\\MONITOR2", "内部 target_device 不动");
        assert!(after.background.coexist_hint_shown, "内部 coexist_hint_shown 不动");
        assert_eq!(after.version, before.version);
        assert!(!apply_reset_all(&mut after), "再次全量恢复幂等");

        // 全量恢复后用户又手动改了「频谱柱数」（after 与 before 该项相同 → 不属于本次 reset 改动字段），撤销必须保留新改动。
        let mut current = after.clone();
        current.spectrum.band_count = 40;
        let merged = merge_reset_undo(&current, &before, &after);
        assert_eq!(
            merged.spectrum.band_count, 40,
            "撤销不得覆盖 reset 后用户对未涉及字段的新修改"
        );
        assert_eq!(merged.theme, before.theme);
        assert_eq!(merged.media_bar, before.media_bar);
        assert!(!merged.visible && merged.target_device == "DISPLAY\\MONITOR2" && merged.background.coexist_hint_shown);

        // 页级 undo：只还原 reset 改过的字段。
        let mut page_before = custom_page_fixture();
        page_before.lyric_cur_epx = 23;
        page_before.theme = ThemeMode::Dark;
        let mut page_after = page_before.clone();
        assert_eq!(apply_page_reset(&mut page_after, "appearance"), Some(true));
        let mut page_current = page_after.clone();
        page_current.lyric_cur_epx = 17; // 布局页后续修改
        let page_merged = merge_reset_undo(&page_current, &page_before, &page_after);
        assert_eq!(page_merged.lyric_cur_epx, 17);
        assert_eq!(page_merged.theme, ThemeMode::Dark, "外观 reset 过的 theme 随撤销还原");
    }

    fn custom_page_fixture() -> meowody_core::Config {
        meowody_core::Config::default()
    }

    #[test]
    fn batch10_undo_json_and_embedded_html_contract() {
        assert_eq!(undo_state_json(None, None, 0)["available"], false);
        assert_eq!(undo_state_json(None, None, 0)["seq"], 0);
        let undo = ResetUndo {
            token: 7,
            label: "外观".to_string(),
            before: meowody_core::Config::default(),
            after: meowody_core::Config::default(),
        };
        let v = undo_state_json(Some(&undo), Some("已恢复「外观」默认设置"), 3);
        assert_eq!(v["available"], true);
        assert_eq!(v["token"], 7);
        assert_eq!(v["label"], "外观");
        assert_eq!(v["seq"], 3);

        for id in [
            "search-results",
            "search-result-list",
            "search-empty",
            "search-suggestions",
            "reset-all-button",
            "reset-all-modal",
            "reset-all-confirm",
            "reset-all-cancel",
            "undo-reset-bar",
            "undo-reset-button",
            "dismiss-reset-undo",
            "save-error-banner",
            "save-error-detail",
            "save-error-retry",
        ] {
            assert!(
                WEB_SETTINGS_HTML.contains(&format!("id=\"{id}\"")),
                "批次 10 HTML 缺少 #{id}"
            );
        }
        assert!(
            WEB_SETTINGS_HTML.contains("type: 'undo_reset'"),
            "前端必须发送 undo_reset 消息"
        );
        assert!(
            WEB_SETTINGS_HTML.contains("type: 'reset_all'"),
            "确认后必须发送 reset_all 消息"
        );
        assert!(
            WEB_SETTINGS_HTML.contains("type: 'dismiss_reset_undo'"),
            "关闭撤销条必须发送 dismiss_reset_undo"
        );
        assert!(WEB_SETTINGS_HTML.contains("batch10"), "应带批次 10 标识供协议自检");
    }

    #[test]
    fn v21_state_json_exposes_real_meta_base_fields() {
        let config = meowody_core::Config::default();
        let meta = Meta {
            hwnd: 0,
            created: Instant::now(),
            runtime_version: "159.0.4402.55".to_string(),
            debug_port: None,
            theme_dark: false,
        };
        let ui_meta = crate::settings::SettingsUiMeta {
            edge: "left".into(),
            direction_label: "自动 · 竖排（左侧）".into(),
            vertical: true,
            reduce_motion: true,
            high_contrast: false,
            hotkey_status: "5 / 5 已生效".into(),
            hotkeys_registered: 5,
            hotkeys_total: 5,
            ..Default::default()
        };
        let text = build_state_json_with_diagnostics(
            &config,
            &meta,
            false,
            false,
            &SaveState::Saved,
            "ready",
            "",
            Path::new(r"C:\Users\Tester\AppData\Local\Meowody\logs"),
            &undo_state_json(None, None, 0),
            &ui_meta,
        );
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        let m = &value["meta"];
        assert_eq!(m["edge"], "left");
        assert_eq!(m["direction_label"], "自动 · 竖排（左侧）");
        assert_eq!(m["vertical"], true);
        assert_eq!(m["reduce_motion"], true);
        assert_eq!(m["high_contrast"], false);
        assert_eq!(m["hotkey_status"], "5 / 5 已生效");
        assert_eq!(m["hotkeys_registered"], 5);
        assert_eq!(m["hotkeys_total"], 5);
        // 既有字段仍在。
        assert_eq!(m["protocol"], 2);
        assert_eq!(m["theme"], "light");
        // v2.1 B3：effective 随 state 下发；previews 已整体删除。
        let eff = &value["effective"];
        assert_eq!(eff["direction"]["edge"], "left");
        assert_eq!(eff["direction"]["vertical"], true);
        assert_eq!(eff["lyrics"]["font_epx"]["cur"], 19);
        assert_eq!(eff["lyrics"]["ink_lit"]["r"], 255);
        // v2.6.0 歌词弹性动画（v2.6.1 起临界阻尼无过冲）：标准档 D=300 → 弹簧响应 0.72D=216、阻尼比 1.0、
        // 单行收敛 0.90D=270、L1 启动延迟 0.34D=102、L2 错峰 0.12D=36、
        // 旧行离场位移 6 Epx、新行起始偏移 12 Epx、总时长 102+36+270=408 ms；
        // 成对行与单行同表同 D。
        let lt_single = &eff["lyrics"]["line_transition"]["single"];
        assert_eq!(lt_single.as_object().unwrap().len(), 8);
        assert!((lt_single["response_ms"].as_f64().unwrap() - 216.0).abs() < 1e-3);
        assert!((lt_single["damping_ratio"].as_f64().unwrap() - 1.0).abs() < 1e-4);
        assert!((lt_single["settle_ms"].as_f64().unwrap() - 270.0).abs() < 1e-3);
        assert!((lt_single["enter_delay_ms"].as_f64().unwrap() - 102.0).abs() < 1e-3);
        assert!((lt_single["stagger_ms"].as_f64().unwrap() - 36.0).abs() < 1e-3);
        assert_eq!(lt_single["exit_shift_epx"], 6.0);
        assert_eq!(lt_single["enter_shift_epx"], 12.0);
        assert!((lt_single["total_ms"].as_f64().unwrap() - 408.0).abs() < 1e-3);
        for gone in ["enter_ms", "leave_ms"] {
            assert!(
                lt_single.get(gone).is_none(),
                "line_transition.single 不得再含旧字段 {gone}"
            );
        }
        assert_eq!(
            eff["lyrics"]["line_transition"]["paired"],
            eff["lyrics"]["line_transition"]["single"]
        );
        assert_eq!(eff["motion"]["tier"], "reduced");
        assert!(value.get("previews").is_none(), "state 不再下发 previews");
        // 歌词护罩字段已整体删除；自动柔罩 scrim 仍保留。
        for gone in ["shroud_effective", "shroud_note", "shroud_note_code"] {
            assert!(eff["lyrics"].get(gone).is_none(), "effective.lyrics 不得再含 {gone}");
        }
        assert!(
            eff["lyrics"]["legibility"].get("shroud_base_alpha").is_none(),
            "effective.lyrics.legibility 不得再含 shroud_base_alpha"
        );
        assert!(
            eff["lyrics"]["legibility"]["scrim"].is_object(),
            "自动柔罩 scrim 必须保留"
        );
    }

    fn b3_user_like_config() -> meowody_core::Config {
        // 对齐用户 config.toml 的关键值（不改 Config::default）。
        let mut config = meowody_core::Config {
            lyric_cur_epx: 21,
            ..Default::default()
        };
        config.theme = ThemeMode::Light;
        config.lyrics.spacing.preset = LyricSpacingPreset::Rich;
        config.lyrics.spacing.cover_spectrum_gap_epx = 6;
        config.lyrics.spacing.spectrum_lyrics_gap_epx = 8;
        config.lyrics.motion.duration = LyricMotionDuration::Long;
        config.lyrics.karaoke.lit_color = LyricColorPreset::White;
        config.lyrics.karaoke.rest_color = LyricColorPreset::White;
        config.lyrics.karaoke.lit_opacity = 100;
        config.lyrics.karaoke.rest_opacity = 80;
        config.spectrum.sensitivity_percent = 10;
        config.media_bar.cover_glow = false;
        config
    }

    #[test]
    fn v22_effective_json_matches_lyrics_ink_and_scrim() {
        let config = b3_user_like_config();
        let meta = crate::settings::SettingsUiMeta {
            edge: "left".into(),
            direction_label: "自动 · 竖排（左侧）".into(),
            vertical: true,
            ..crate::settings::SettingsUiMeta::default()
        };
        let meta_json = Meta {
            hwnd: 0,
            created: Instant::now(),
            runtime_version: "159.0.4402.55".to_string(),
            debug_port: None,
            theme_dark: false,
        };
        let text = build_state_json_with_diagnostics(
            &config,
            &meta_json,
            false,
            false,
            &SaveState::Saved,
            "ready",
            "",
            Path::new(r"C:\Users\Tester\AppData\Local\Meowody\logs"),
            &undo_state_json(None, None, 0),
            &meta,
        );
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        let ly = &value["effective"]["lyrics"];
        // 白字：真机与有效值同源为白色（不再是 JS 假墨字 #111821）。
        assert_eq!(ly["ink_lit"]["r"], 255);
        assert_eq!(ly["ink_lit"]["g"], 255);
        assert_eq!(ly["ink_lit"]["b"], 255);
        assert_eq!(ly["ink_lit"]["a"], 255);
        assert_eq!(ly["ink_lit"]["css"], "rgba(255, 255, 255, 1.000)");
        assert_eq!(ly["font_epx"]["cur"], 21);
        assert_eq!(ly["font_epx"]["next"], 18);
        assert_eq!(ly["font_px"]["cur"], 21);
        assert_eq!(ly["font_px"]["next"], 18);
        assert_eq!(ly["next_medium_weight"], true);
        // 场景固定静水且材质透明：背景估算为任务栏半透明合成基线灰 [0x69, 0x69, 0x69]。
        assert_eq!(ly["legibility"]["bg_est"], serde_json::json!([105, 105, 105]));
        assert_eq!(ly["legibility"]["polarity"], "dark");
        let scrim_alpha = ly["legibility"]["scrim"]["alpha"].as_f64().unwrap();
        assert!((0.0..=0.62).contains(&scrim_alpha), "静水白字柔罩 alpha={scrim_alpha}");
        assert!(
            ly["legibility"]["contrast_on_bg"].as_f64().unwrap() >= 4.5,
            "白字在静水灰底上无需柔罩也应有足够对比度"
        );
        assert!(ly["legibility"]["contrast_with_scrim"].as_f64().unwrap() >= 4.5);
        assert_eq!(ly["legibility"]["scrim"]["rgb"], serde_json::json!([3, 6, 11]));
        assert_eq!(ly["legibility"]["scrim"]["pad_epx"], 4.0);
        assert_eq!(ly["legibility"]["scrim"]["feather_epx"], 10.0);
        // 歌词护罩字段已整体删除（自动柔罩 scrim 仍在，上面已断言）。
        for gone in ["shroud_effective", "shroud_note", "shroud_note_code"] {
            assert!(ly.get(gone).is_none(), "effective.lyrics 不得再含已删除字段 {gone}");
        }
        assert!(
            ly["legibility"].get("shroud_base_alpha").is_none(),
            "effective.lyrics.legibility 不得再含 shroud_base_alpha"
        );
        // v2.6.0 歌词弹性动画：long 档 D=480；单行与成对行同表同 D；
        // 弹簧响应 0.72D=345.6、单行收敛 0.90D=432、L1 启动延迟 0.34D=163.2、
        // L2 错峰 0.12D=57.6、旧行离场位移 6 Epx、新行起始偏移 12 Epx、
        // 总时长 163.2+57.6+432=652.8 ms。
        assert_eq!(ly["duration_ms"]["single"], 480);
        assert_eq!(ly["duration_ms"]["paired"], 480);
        let lt_single = &ly["line_transition"]["single"];
        let lt_paired = &ly["line_transition"]["paired"];
        let d_ms = 480.0_f64;
        assert_eq!(lt_single.as_object().unwrap().len(), 8);
        assert!((lt_single["response_ms"].as_f64().unwrap() - d_ms * 0.72).abs() < 1e-3);
        assert!((lt_single["damping_ratio"].as_f64().unwrap() - 1.0).abs() < 1e-4);
        assert!((lt_single["settle_ms"].as_f64().unwrap() - d_ms * 0.90).abs() < 1e-3);
        assert!((lt_single["enter_delay_ms"].as_f64().unwrap() - d_ms * 0.34).abs() < 1e-3);
        assert!((lt_single["stagger_ms"].as_f64().unwrap() - d_ms * 0.12).abs() < 1e-3);
        assert_eq!(lt_single["exit_shift_epx"], 6.0);
        assert_eq!(lt_single["enter_shift_epx"], 12.0);
        assert!((lt_single["total_ms"].as_f64().unwrap() - d_ms * 1.36).abs() < 1e-3);
        for gone in ["enter_ms", "leave_ms"] {
            assert!(
                lt_single.get(gone).is_none(),
                "line_transition.single 不得再含旧字段 {gone}"
            );
        }
        assert_eq!(lt_paired, lt_single, "成对行与单行同表同 D（弹簧过渡时间线）");
        // 频谱有效值：用户 sensitivity=10 原值保留；effective.spectrum 不再携带已删除的 bottom_wave。
        assert_eq!(value["effective"]["spectrum"]["band_count"], config.spectrum.band_count);
        assert_eq!(
            value["effective"]["spectrum"]["color_rgb"],
            serde_json::json!([255, 255, 255])
        );
        assert!(value["effective"]["spectrum"].get("bottom_wave").is_none());
        // 全部预览后端已删除：state 不再下发 previews。
        assert!(value.get("previews").is_none(), "state 不再下发 previews");
    }

    /// `effective.spectrum.color_rgb` 的 cover 取色来源改由本地常量提供，取值必须与原
    /// `meowody_core::preview::EXAMPLE_COVER_ACCENT` 一致（`[126, 202, 218]`）。
    #[test]
    fn effective_spectrum_cover_source_keeps_legacy_cover_accent() {
        assert_eq!(SETTINGS_COVER_ACCENT, [126, 202, 218]);
        let ui_meta = crate::settings::SettingsUiMeta::default();

        let mut config = meowody_core::Config::default();
        config.spectrum.color_source = SpectrumColorSource::Cover;
        let value = build_effective_json(&config, true, &ui_meta);
        assert_eq!(
            value["spectrum"]["color_rgb"],
            serde_json::json!([126, 202, 218]),
            "cover 取色来源沿用原 EXAMPLE_COVER_ACCENT 取值"
        );
        assert_eq!(value["spectrum"]["color_css"], "rgb(126, 202, 218)");

        config.spectrum.color_source = SpectrumColorSource::Foreground;
        let value = build_effective_json(&config, true, &ui_meta);
        assert_eq!(
            value["spectrum"]["color_rgb"],
            serde_json::json!([255, 255, 255]),
            "foreground 取色来源仍用歌词 lit 色"
        );
    }

    #[test]
    fn v21_b3_embedded_html_is_single_source_and_fake_state_free() {
        // ① 唯一控件：媒体条光效只剩封面柔光；空闲时保留背景只剩背景页 data-bg-key 控件；
        //    背景页材质下拉各 1 个（按真实物理控件计）。
        let count_input = |key: &str| {
            WEB_SETTINGS_HTML
                .matches(&format!("type=\"checkbox\" data-key=\"{key}\""))
                .count()
        };
        assert_eq!(count_input("media_bar_cover_glow"), 1);
        assert_eq!(count_input("media_bar_lyric_shroud"), 0, "歌词护罩开关应已删除");
        assert_eq!(count_input("keep_when_idle"), 0, "外观页 keep_when_idle 开关行应已删除");
        assert_eq!(
            WEB_SETTINGS_HTML
                .matches("type=\"checkbox\" data-bg-key=\"keep_when_idle\"")
                .count(),
            1,
            "背景页应保留唯一的 data-bg-key=keep_when_idle 控件"
        );
        // 任务栏材质只剩背景页一份（外观页「色彩与材质」整组删除）。
        assert_eq!(WEB_SETTINGS_HTML.matches("id=\"bg-material-button\"").count(), 1);
        assert_eq!(WEB_SETTINGS_HTML.matches("id=\"bg-material-menu\"").count(), 1);
        assert_eq!(WEB_SETTINGS_HTML.matches("id=\"material-button\"").count(), 0);
        assert_eq!(WEB_SETTINGS_HTML.matches("id=\"material-menu\"").count(), 0);
        // 底边声波叠加层已删除（外观页 + 频谱页两个开关都不再存在）。
        assert_eq!(count_input("media_bar_bottom_wave"), 0);
        // ② 断链清零：不再有 #ic-chev，chevron 引用至少 4 处。
        assert!(!WEB_SETTINGS_HTML.contains("href=\"#ic-chev\""));
        assert!(WEB_SETTINGS_HTML.matches("href=\"#ic-chevron\"").count() >= 4);
        // ③ 假状态 / 假公式 / 重复卡清理，以及已删除功能（场景选择 / 场景复位 / 封面色染色 /
        // 方向行 / 三页预览 DOM / 底边声波开关）不得在页面残留。
        for forbidden in [
            "scene-sync-card",
            "scene-fx",
            "scene-adv",
            "pvInk",
            "pvResolveColor",
            "has-shield",
            "#FFF0C2",
            "240 ms 柔和过渡",
            "自动 · 横排</span>",
            "回到静水",
            "与任务栏媒体条上的播放",
            "显示 / 隐藏歌词窗口",
            "歌词浮窗",
            "2.0.0",
            "data-scene",
            "scene-reset",
            "scene-custom-pill",
            "scene_preset",
            "media_bar_bottom_wave",
            "media_bar_lyric_shroud",
            "lyric-shroud",
            "lyric_shroud",
            "label-mb-shroud",
            "歌词护罩",
            "keep-idle-appearance",
            "data-key=\"keep_when_idle\"",
            "cover_tint",
            "current_line_cover_tint",
            "id=\"material-button\"",
            "id=\"material-menu\"",
            "id=\"direction-pill\"",
            "id=\"direction-label\"",
            "id=\"label-direction\"",
            "id=\"pv-shroud\"",
            "id=\"pv-shroud-note\"",
            "id=\"pv-fallback\"",
            "data-pv-view",
            "data-pv-sample",
            "id=\"spec-preview-svg\"",
            "id=\"lp-svg\"",
            "bg-preview",
            "pv-bg",
            "preview-head",
            "preview-cap",
            "b9-preview-summary",
            "previews",
            "应用当前场景的默认光效",
        ] {
            assert!(!WEB_SETTINGS_HTML.contains(forbidden), "页面仍残留: {forbidden}");
        }
        // ④ 新结构 / 新文案存在。
        for required in [
            "id=\"settings-backdrop-row\"",
            "data-settings-backdrop=\"glass\"",
            "data-settings-backdrop=\"frosted\"",
            "data-settings-backdrop=\"opaque\"",
            "class=\"tile backdrop-card\"",
            "id=\"bg-inert-note\"",
            "id=\"hotkeys-status-pill\"",
            "id=\"hotkeys-retry\"",
            "重新尝试注册",
            "si('layout-transition'",
            "si('motion-duration'",
            "si('hotkey-next'",
            "si('hotkey-toggle-visible'",
            "换行整列位移动画",
            "data-key=\"layout_transition_enabled\"",
            "data-layout-duration=\"long\"",
            "显示 / 隐藏媒体条",
            "id=\"hk-row-visible\"",
            "id=\"hk-row-next\"",
            "data-key=\"lyrics_animate_centering\"",
            "背景层详细设置",
            "id=\"diag-stat-direction\"",
            "id=\"diag-stat-motion\"",
            "batch10",
        ] {
            assert!(WEB_SETTINGS_HTML.contains(required), "页面缺少: {required}");
        }
    }

    /// v2.5.1：外观页「设置窗口背景」改为三张 tile 卡片（配色主题同款），并删除外观页重复的空闲开关、
    /// 歌词护罩开关与全部预览 DOM；背景页仍保留 `data-bg-key="keep_when_idle"` 与 `bg-inert-note`。
    #[test]
    fn v251_appearance_backdrop_tiles_and_removed_controls_contract() {
        let html = WEB_SETTINGS_HTML;
        // ① 容器：仍是 #settings-backdrop-row，但挂在 .tile-grid.tile-grid--3 + role="radiogroup" 上。
        let row_anchor = html
            .find("id=\"settings-backdrop-row\"")
            .expect("缺少 #settings-backdrop-row");
        let row_tag_start = html[..row_anchor].rfind('<').expect("背景卡片容器标签起点");
        let row_tag_end = row_anchor + html[row_anchor..].find('>').expect("背景卡片容器标签结束");
        let row_tag = &html[row_tag_start..=row_tag_end];
        for needle in ["tile-grid", "tile-grid--3", "role=\"radiogroup\""] {
            assert!(row_tag.contains(needle), "背景卡片容器缺少 {needle}：{row_tag}");
        }
        // ② 三张 .tile.backdrop-card：各自带 data-settings-backdrop、.tile-media 预览图与 .tile-label 单选圆点+名称。
        for (mode, label) in [("glass", "玻璃"), ("frosted", "磨砂"), ("opaque", "不透明")] {
            let attr = format!("data-settings-backdrop=\"{mode}\"");
            let pos = html[row_anchor..]
                .find(&attr)
                .map(|i| row_anchor + i)
                .unwrap_or_else(|| panic!("缺少背景卡片 {attr}"));
            let tag_start = html[..pos].rfind('<').expect("背景卡片标签起点");
            let tag_end = pos + html[pos..].find('>').expect("背景卡片标签结束");
            let tag = &html[tag_start..=tag_end];
            let class_attr = tag
                .find("class=\"")
                .map(|i| &tag[i + "class=\"".len()..])
                .and_then(|rest| rest.split('"').next())
                .unwrap_or_else(|| panic!("背景卡片缺少 class 属性：{tag}"));
            let classes: Vec<&str> = class_attr.split_whitespace().collect();
            assert!(
                classes.contains(&"tile") && classes.contains(&"backdrop-card"),
                "背景卡片应同时带 tile / backdrop-card 类：{tag}"
            );
            assert!(tag.contains("role=\"radio\""), "背景卡片应带 role=\"radio\"：{tag}");
            // 卡片主体（到本卡结束的最短片段）必须包含 .tile-media 与 .tile-label + 名称。
            let card_end = html[tag_end..]
                .find("data-settings-backdrop=")
                .map(|i| tag_end + i)
                .unwrap_or(html.len());
            let card = &html[tag_start..card_end];
            assert!(card.contains("tile-media"), "背景卡片 {mode} 缺少 .tile-media：{card}");
            assert!(card.contains("tile-label"), "背景卡片 {mode} 缺少 .tile-label：{card}");
            assert!(
                card.contains(&format!("class=\"tile-name\">{label}<")),
                "背景卡片 {mode} 缺少名称「{label}」：{card}"
            );
            assert!(
                card.contains("class=\"radio\""),
                "背景卡片 {mode} 缺少单选圆点 .radio：{card}"
            );
        }
        // 磨砂卡带「默认」标签。
        let frosted_pos = html[row_anchor..]
            .find("data-settings-backdrop=\"frosted\"")
            .map(|i| row_anchor + i)
            .expect("磨砂卡");
        let frosted_end = frosted_pos
            + html[frosted_pos..]
                .find("data-settings-backdrop=\"opaque\"")
                .expect("不透明卡");
        let frosted_card = &html[frosted_pos..frosted_end];
        assert!(
            frosted_card.contains("<span class=\"tag\">默认</span>"),
            "磨砂卡应带「默认」标签：{frosted_card}"
        );
        // ③ 点击仍发 set settings_backdrop（tile 卡片绑定，不再走旧 segmented 的 wireB9Radio）。
        assert!(
            html.contains("key: 'settings_backdrop'"),
            "页面必须仍发送 settings_backdrop"
        );
        assert!(html.contains("backdropCards"), "页面应使用 backdropCards 绑定背景卡片");
        assert!(
            html.contains("selectBackdrop("),
            "页面应通过 selectBackdrop 选择背景档位"
        );
        assert!(
            !html.contains("wireB9Radio(backdropModeButtons"),
            "背景档位已改为 tile 卡片，不应再走旧 wireB9Radio(backdropModeButtons, ...)"
        );
        // ④ 外观页只保留封面柔光；keep_when_idle 只在背景页（data-bg-key）。
        assert!(
            html.contains("data-key=\"media_bar_cover_glow\""),
            "媒体条光效卡片应保留 media_bar_cover_glow"
        );
        assert!(
            html.contains("data-bg-key=\"keep_when_idle\""),
            "背景页应保留 data-bg-key=keep_when_idle 控件"
        );
        assert!(html.contains("id=\"bg-inert-note\""), "背景页应保留 bg-inert-note");
        // ⑤ 已删除的控件 / 预览 DOM / 调试字段不得残留。
        for gone in [
            "media_bar_lyric_shroud",
            "lyric-shroud",
            "lyric_shroud",
            "label-mb-shroud",
            "歌词护罩",
            "data-key=\"keep_when_idle\"",
            "keep-idle-appearance",
            "bg-preview-img",
            "bg-preview-summary",
            "bg-preview-layer",
            "bg-preview-tag",
            "pv-bg",
            "preview-head",
            "preview-cap",
            "b9-preview-summary",
            "previews",
        ] {
            assert!(!html.contains(gone), "页面仍残留已删除内容: {gone}");
        }
    }

    #[test]
    fn v21_b3_embedded_html_has_no_font_below_10_5px() {
        let html = WEB_SETTINGS_HTML;
        let mut rest = html;
        let mut violations: Vec<String> = Vec::new();
        while let Some(pos) = rest.find("font-size:") {
            let after = &rest[pos + "font-size:".len()..];
            let end = after.find(';').or_else(|| after.find('}')).or_else(|| after.find('"'));
            if let Some(end) = end {
                let raw = after[..end].trim();
                if let Some(px) = raw.strip_suffix("px")
                    && let Ok(v) = px.trim().parse::<f64>()
                    && v < 10.5
                {
                    violations.push(format!("font-size:{raw}"));
                }
                rest = &after[end..];
            } else {
                break;
            }
        }
        assert!(violations.is_empty(), "存在 <10.5px 的信息性文本规则: {violations:?}");
    }

    // ------------------------------------------------------------------
    // v2.2 P7「取景毛玻璃」
    // ------------------------------------------------------------------

    /// P4：状态 JSON 与外观页复位包含 `settings_backdrop`（默认磨砂、三档可往返）。
    #[test]
    fn p4_settings_backdrop_state_and_appearance_reset() {
        let meta = Meta {
            hwnd: 0,
            created: Instant::now(),
            runtime_version: "test".to_string(),
            debug_port: None,
            theme_dark: true,
        };
        let defaults = meowody_core::Config::default();
        assert_eq!(defaults.settings_backdrop, SettingsBackdrop::Frosted);
        let value: serde_json::Value = serde_json::from_str(&build_state_json(
            &defaults,
            &meta,
            true,
            false,
            &SaveState::Saved,
            "ready",
        ))
        .expect("valid json");
        assert_eq!(value["config"]["settings_backdrop"], "frosted");

        for mode in SettingsBackdrop::ALL {
            let config = meowody_core::Config {
                settings_backdrop: mode,
                ..Default::default()
            };
            let value: serde_json::Value = serde_json::from_str(&build_state_json(
                &config,
                &meta,
                true,
                false,
                &SaveState::Saved,
                "apply",
            ))
            .expect("valid json");
            assert_eq!(value["config"]["settings_backdrop"], mode.as_str());
        }
        // 外观页恢复默认把玻璃 / 不透明复位回磨砂。
        for mode in [SettingsBackdrop::Glass, SettingsBackdrop::Opaque] {
            let mut config = meowody_core::Config {
                settings_backdrop: mode,
                ..Default::default()
            };
            assert_eq!(apply_page_reset(&mut config, "appearance"), Some(true));
            assert_eq!(config.settings_backdrop, SettingsBackdrop::Frosted);
        }
    }

    #[test]
    fn h01_alive_check_precedes_controller_write() {
        // H-01 回归：`create_controller` 返回后必须**先**做窗口存活检查，
        // **再**把控制器写进 `(*state_ptr).controller` —— 初始化期间用户 Alt+F4
        // 会触发 WM_DESTROY 释放 state，先写后查就是对已释放内存写入。
        let manifest = env!("CARGO_MANIFEST_DIR");
        let src = std::fs::read_to_string(format!("{manifest}/src/web_settings.rs")).expect("读 web_settings.rs");
        let cut = src.rfind("#[cfg(test)]").expect("测试模块标记");
        let production = &src[..cut];
        let step5 = production
            .find("---- 5) 控制器 + CoreWebView2 ----")
            .expect("定位控制器创建段");
        let step6 = production[step5..]
            .find("---- 6) 视图设置 ----")
            .map(|i| step5 + i)
            .unwrap_or(production.len());
        let body = &production[step5..step6];
        let alive = body
            .find("if !window_alive_with_state(hwnd, state_ptr)")
            .expect("控制器创建后必须先做存活检查");
        let write = body
            .find("(*state_ptr).controller = Some(controller)")
            .expect("存活时才挂载控制器");
        let close_on_dead = body.find("controller.Close()").expect("窗口已销毁时必须就地关闭控制器");
        assert!(alive < write, "存活检查必须先于写入（H-01 use-after-free）");
        assert!(alive < close_on_dead, "存活检查失败路径要关闭控制器");
    }

    /// P1-19 回归：窗口类只注册一次；注册失败必须释放新画刷；窗口创建后把类背景刷
    /// 同步到当前主题（否则关掉重开且主题切换时仍用首次注册的旧颜色）。
    #[test]
    fn register_class_once_and_theme_brush_synced_after_create() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let src = std::fs::read_to_string(format!("{manifest}/src/web_settings.rs")).expect("读 web_settings.rs");
        let cut = src.rfind("#[cfg(test)]").expect("测试模块标记");
        let production = &src[..cut];
        let start = production
            .find("fn register_class(hinstance: HINSTANCE, theme_dark: bool)")
            .expect("register_class");
        let tail = &production[start..];
        let end = tail.find("\nfn theme_color(").expect("theme_color 紧随其后");
        let body = &tail[..end];
        let guard = body.find("if REGISTERED.get().is_some()").expect("OnceLock 守门");
        let register = body.find("RegisterClassW(&wc)").expect("注册");
        assert!(guard < register, "已注册时必须在 RegisterClassW 之前直接返回");
        // v2.3.5：类注册不再建刷（原生亚克力档需要空刷，非原生档由 apply_class_background 按档位建刷）。
        assert!(
            body.contains("hbrBackground: HBRUSH::default()"),
            "注册类时背景刷必须为空"
        );
        assert!(
            !body.contains("CreateSolidBrush"),
            "register_class 不得再建刷（避免非原生档泄漏）"
        );

        let show = production
            .find("apply_class_background(hwnd, theme_dark, backdrop_solid(backdrop_mode, &backdrop));")
            .expect("创建窗口后同步主题刷");
        let cw = production.find("CreateWindowExW(").expect("CreateWindowExW");
        assert!(
            show > cw,
            "apply_class_background 必须在 CreateWindowExW 之后（需要窗口句柄）"
        );

        let apply_start = production
            .find("fn apply_class_background(")
            .expect("apply_class_background");
        let apply_tail = &production[apply_start..];
        let apply_end = apply_tail.find("\n///").expect("函数结束");
        let apply_body = &apply_tail[..apply_end];
        assert!(
            apply_body.contains("SetClassLongPtrW(hwnd, GCLP_HBRBACKGROUND"),
            "必须替换类背景刷"
        );
        assert!(apply_body.contains("CreateSolidBrush"), "实色档必须建主题实色刷");
        assert!(apply_body.contains("if solid"), "透底档必须使用空刷");
        assert!(apply_body.contains("DeleteObject"), "旧画刷必须释放（不泄漏）");
    }

    #[test]
    fn v22_p6_segmented_b9_chip_resets_legacy_min_height() {
        // v2.2 P6 验收（§9.4 第 6 项）发现：旧 `.b9-chip` 的 `min-height: 34px` 没被
        // `.segmented > .b9-chip` 重置，min-height 压过 height → 12 个分段按钮实际 34px（规范 26px）。
        // 这里锁住重置，避免再次回退。
        let html = WEB_SETTINGS_HTML;
        let start = html.find(".segmented > .b9-chip {").expect("分段兼容规则");
        let rest = &html[start..];
        let end = rest.find("\n}").expect("规则块结束");
        let rule = &rest[..end];
        assert!(
            rule.contains("min-height: 0"),
            "必须重置 min-height，否则 min-height 压过 height（按钮会回到 34px）"
        );
        assert!(rule.contains("height: 26px"), "分段按钮高度应为 26px");
    }

    // ------------------------------------------------------------------
    // v2.2 P6 收尾修复（2026-12-28）：遮罩层 / 深色遮罩 / 侧栏 gap / 滑块宽 / 按下反馈
    // ------------------------------------------------------------------

    #[test]
    fn v22_p6_nav_group_no_longer_overrides_nav_list_flex() {
        // P1：<nav class="nav-list nav-group"> 的 .nav-list{display:flex;gap:2px} 被 .nav-group{display:block} 覆盖。
        let html = WEB_SETTINGS_HTML;
        assert!(
            html.contains(".nav-group:not(.nav-list) { display: block; }"),
            "必须把 display:block 限定在非 nav-list 的 .nav-group 上"
        );
        assert!(
            !html.contains(".nav-group { display: block; }"),
            "裸 .nav-group{{display:block}} 会再次盖掉 .nav-list 的 flex + gap:2px"
        );
        assert!(html.contains(".nav-list { display: flex; flex-direction: column; gap: 2px; margin-bottom: 0; }"));
        // 两条导航组确实同时带两个类。
        assert_eq!(html.matches("class=\"nav-list nav-group\"").count(), 2);
    }

    #[test]
    fn v22_p6_inline_range_sliders_are_220px_wide() {
        // P1：规范 §5.6 `.range{width:220px}`（DESIGN_DETAILED.md:437），产品此前 160px。
        let html = WEB_SETTINGS_HTML;
        // 注意：文末还有一条 @media (max-width: 900px) 的窄窗适配（min-width:180 / 滑块 110），
        // 这里要锁的是默认桌面宽度的主规则。
        let start = html.find(".row-side--range {\n  gap: 10px;").expect("滑块行主规则");
        let rest = &html[start..];
        let end = rest.find("\n}").expect("滑块行规则结束");
        let rule = &rest[..end];
        assert!(rule.contains("min-width: 300px"), "行侧容器要容纳 220 滑块 + 数值");
        let rstart = html.find(".row-side--range .spec-range-input {").expect("滑块尺寸规则");
        let rrest = &html[rstart..];
        let rend = rrest.find("\n}").expect("滑块尺寸规则结束");
        let rrule = &rrest[..rend];
        assert!(rrule.contains("flex: 0 0 220px"), "滑块 flex-basis 应为 220px");
        assert!(rrule.contains("width: 220px"), "滑块宽应为 220px");
        assert!(!rrule.contains("160px"), "不应再有 160px");
        // 歌词页过渡带滑块（v2.2 评审 P1-1）也必须走同一套 220px 规则。
        let feather = html.find("id=\"lyrics-feather-range\"").expect("缺少过渡带滑块");
        let row_start = html[..feather].rfind("<div class=\"row").expect("过渡带所在行");
        let tag_end = feather + html[feather..].find('>').expect("过渡带滑块标签未闭合");
        let feather_row = &html[row_start..=tag_end];
        assert!(
            feather_row.contains("class=\"row-side row-side--range\""),
            "过渡带滑块必须在 .row-side--range 里：{feather_row}"
        );
        assert!(
            feather_row.contains("class=\"spec-range-input\""),
            "过渡带滑块必须用 .spec-range-input：{feather_row}"
        );
    }

    #[test]
    fn v22_p6_press_feedback_covers_every_clickable_control_family() {
        // 条目 7①：188 个控件实例此前只有 37 个（26 开关 + 11 按钮）有 :active。
        // 统一压暗规则必须覆盖 walk 查出来的其余全部控件族。
        // 评审 P2-1：.mini-option / .search-result-item / .search-close-btn / .search-suggestion
        // 这 4 类次级可点控件实测 hover→pressed 计算样式零变化，也必须进统一块；
        // 并与页面暴露的运行时清单 PRESS_FEEDBACK_FAMILIES 做双向交叉校验。
        let html = WEB_SETTINGS_HTML;
        let start = html.find("v2.2 P6 修复 · 按下反馈").expect("按下反馈规则块");
        let rest = &html[start..];
        let end = rest.find("</style>").expect("样式块结束");
        let block = &rest[..end];
        for sel in [
            ".nav-item:active",
            ".wc:active",
            ".reset-all-btn:active",
            ".row--link:active",
            ".mini-select:active",
            ".spec-style:active",
            ".seg:active",
            ".swatch:active",
            ".tile:active",
            ".spec-range-input:active",
            ".diag-log:active",
            // 评审 P2-1：4 类次级可点控件。
            ".mini-option:active",
            ".search-result-item:active",
            ".search-close-btn:active",
            ".search-suggestion:active",
        ] {
            assert!(block.contains(sel), "按下反馈缺少选择器: {sel}");
        }
        assert!(block.contains("filter: brightness(.95)"), "统一按下压暗值");
        assert!(
            block.contains(".btn-primary:not(:disabled):active { filter: brightness(.95); }"),
            "主按钮 hover/active 同色，需单独补压暗"
        );
        assert!(
            block.contains(".search input:active { background: var(--press); border-radius: 6px; }"),
            "搜索框输入区按下需有浅底"
        );
        // 原有 9 条 :active（开关 / 按钮 / 主按钮 / 确认危险按钮）不能丢。
        for keep in [
            ".switch input:active + .sw-track { filter: brightness(.96); }",
            ".btn:active,",
            ".btn-primary:active { background: var(--accent-strong); }",
            ".app .reset-all-actions .confirm-danger:active { background: var(--danger-soft); }",
        ] {
            assert!(html.contains(keep), "既有按下规则被误删: {keep}");
        }

        // ---- 评审 P2-1：与页面暴露的运行时清单交叉校验（双向）----
        let families = press_feedback_families();
        let rules = css_all_rules();
        for required in [
            ".nav-item",
            ".wc",
            ".reset-all-btn",
            ".row--link",
            ".mini-select",
            ".spec-style",
            ".seg",
            ".swatch",
            ".tile",
            ".spec-range-input",
            ".diag-log",
            ".mini-option",
            ".search-result-item",
            ".search-close-btn",
            ".search-suggestion",
            ".btn",
            ".btn-s",
            ".mini-btn",
            ".retry-btn",
            ".ghost-btn",
            ".btn-primary",
            ".switch input",
        ] {
            assert!(
                families.iter().any(|(_, sel)| sel == required),
                "运行时清单 PRESS_FEEDBACK_FAMILIES 缺少控件族: {required}"
            );
        }
        // 正向：清单里每一类都有一条能匹配到它的 :active 规则，且规则确实改了外观。
        for (name, sel) in &families {
            let hit = rules.iter().any(|(selectors, body)| {
                let body = normalize_css(body);
                selectors.iter().any(|s| selector_matches_family(s, sel))
                    && ["filter:", "background:", "opacity:", "box-shadow:", "color:"]
                        .iter()
                        .any(|prop| body.contains(prop))
            });
            assert!(hit, "控件族 {name}（{sel}）在 CSS 里找不到生效的 :active 规则");
        }
        // 4 类新控件必须落在统一按下块里，且用 filter: brightness(.95)。
        for sel in [
            ".mini-option",
            ".search-result-item",
            ".search-close-btn",
            ".search-suggestion",
        ] {
            let (selectors, body) = rules
                .iter()
                .find(|(selectors, body)| {
                    normalize_css(body).contains("filter: brightness(.95)")
                        && selectors.iter().any(|s| selector_matches_family(s, sel))
                })
                .unwrap_or_else(|| panic!("{sel} 缺少 filter: brightness(.95) 的 :active 规则"));
            assert!(
                normalize_css(body).contains("filter: brightness(.95)"),
                "{sel} 的按下规则必须用 filter: brightness(.95)"
            );
            for selector in selectors {
                assert!(
                    block.contains(selector.as_str()),
                    "{sel} 的按下规则必须写在「v2.2 P6 修复 · 按下反馈」块里：{selector}"
                );
            }
        }
        // 反向：统一块里每一条 brightness(.95) 规则的选择器都必须登记在清单里。
        let mut unified = 0usize;
        for (selectors, body) in &rules {
            if !normalize_css(body).contains("filter: brightness(.95)") {
                continue;
            }
            for selector in selectors {
                if !block.contains(selector.as_str()) {
                    continue;
                }
                unified += 1;
                let base = selector_base(selector);
                assert!(
                    families.iter().any(|(_, sel)| *sel == base),
                    "统一按下块里的选择器 {selector}（基础 {base}）没有登记进 PRESS_FEEDBACK_FAMILIES"
                );
            }
        }
        assert!(
            unified >= 16,
            "统一按下块里只解析到 {unified} 个 brightness(.95) 选择器（应为 11 原有 + 4 新增 + 主按钮）"
        );
        // 清单必须真的暴露给实机脚本。
        assert!(
            html.contains("window.__meowodyPressFamilies = PRESS_FEEDBACK_FAMILIES;"),
            "运行时清单必须挂到 window.__meowodyPressFamilies"
        );
    }

    // ------------------------------------------------------------------
    // v2.2 独立评审 P1（HTML/CSS/JS 侧，2026-12-29）：
    // P1-2 搜索关键词「频段」0 命中 / P1-1 过渡带改滑块 / P1-3 歌词预览竖排裁切 + 兜底卡常驻
    // ------------------------------------------------------------------

    /// 解析 `SEARCH_INDEX` 里的 `si(...)` 条目，返回 `(title, keywords)`。
    /// 口径与页面 `si(id, page, title, where, keywords, sel, focus, hl)` 一致：
    /// 单引号字面量按出现顺序即参数顺序（选择器里只有双引号，不会混）。
    fn search_index_title_keywords() -> Vec<(String, String)> {
        let html = WEB_SETTINGS_HTML;
        let start = html.find("var SEARCH_INDEX = [").expect("缺少 SEARCH_INDEX 声明");
        let rest = &html[start..];
        let end = rest.find("\n  ];").expect("缺少 SEARCH_INDEX 结束");
        let block = &rest[..end];
        let mut out = Vec::new();
        for line in block.lines() {
            let trimmed = line.trim_start();
            if !trimmed.starts_with("si(") {
                continue;
            }
            let mut args: Vec<String> = Vec::new();
            let bytes = trimmed.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    let begin = i + 1;
                    let mut j = begin;
                    while j < bytes.len() && bytes[j] != b'\'' {
                        j += 1;
                    }
                    assert!(j < bytes.len(), "si(...) 存在未闭合的单引号: {trimmed}");
                    args.push(trimmed[begin..j].to_string());
                    i = j + 1;
                } else {
                    i += 1;
                }
            }
            assert!(
                (6..=8).contains(&args.len()),
                "si(...) 参数字面量数应为 6..=8，实际 {}：{trimmed}",
                args.len()
            );
            out.push((args[2].clone(), args[4].clone()));
        }
        out
    }

    #[test]
    fn v22_p1_search_acceptance_keywords_all_hit() {
        // 评审 P1-2：§9.4 交互-06 要求「歌词 / 护罩 / 频段 / 热键 / 日志」都能命中；
        // v2.5.1 删除歌词护罩后，验收词表用同属外观页的「柔光」替代「护罩」（护罩已无任何设置项）。
        // 按页面 matchSearchItems 的真实口径计数：hay = title + ' ' + keywords（都 toLowerCase），
        // 查询词按空白拆分后必须全部 indexOf(term) !== -1。
        let entries = search_index_title_keywords();
        // 精简后删掉了已删除设置的搜索条目（封面色染色 / 外观材质 / 底边声波 / 歌词护罩 / 外观页空闲开关等），
        // 保留项约 56 条，下限仍为 50。
        assert!(
            entries.len() >= 50,
            "SEARCH_INDEX 解析异常：只解析到 {} 条",
            entries.len()
        );
        let mut report = Vec::new();
        for term in ["歌词", "柔光", "频段", "热键", "日志", "背景"] {
            let hits = entries
                .iter()
                .filter(|(title, keywords)| {
                    let hay = format!("{} {}", title.to_lowercase(), keywords.to_lowercase());
                    term.split_whitespace().all(|part| hay.contains(&part.to_lowercase()))
                })
                .count();
            report.push(format!("{term}={hits}"));
            assert!(
                hits > 0,
                "搜索关键词「{term}」命中 0 条（SEARCH_INDEX 的 title + keywords 里没有该词）；当前计数：{}",
                report.join(" / ")
            );
        }
        // 评审建议：侧栏「频谱」导航项的 data-keywords 同步补「频段」。
        let prefix = "data-page=\"spectrum\" data-keywords=\"";
        let nav_start = WEB_SETTINGS_HTML.find(prefix).expect("缺少频谱导航项");
        let nav_rest = &WEB_SETTINGS_HTML[nav_start + prefix.len()..];
        let nav_keywords = &nav_rest[..nav_rest.find('"').expect("data-keywords 未闭合")];
        assert!(
            nav_keywords.contains("频段"),
            "侧栏「频谱」导航项 keywords 缺少「频段」: {nav_keywords}"
        );
    }

    #[test]
    fn v22_p1_lyrics_feather_is_range_slider_snapped_to_seven_steps() {
        // 评审 P1-1：过渡带宽度必须是「滑块 + 数值」（DESIGN.md:226 / DESIGN_DETAILED.md:547），
        // 且界面上显示的值必须等于落盘的值：step=5 的滑块会停在 25/35/40/45，
        // 页面必须自己吸附到后端 LYRICS_FEATHER_STEPS 的 7 档（并列取小）。
        let html = WEB_SETTINGS_HTML;
        let anchor = html
            .find("id=\"lyrics-feather-range\"")
            .expect("缺少过渡带滑块 #lyrics-feather-range");
        let tag_start = html[..anchor].rfind('<').expect("滑块标签起点");
        let tag_end = anchor + html[anchor..].find('>').expect("滑块标签结束");
        let tag = &html[tag_start..=tag_end];
        for needle in [
            "class=\"spec-range-input\"",
            "type=\"range\"",
            "min=\"0\"",
            "max=\"50\"",
            "step=\"5\"",
            "data-lyrics-feather=",
            "aria-label=",
        ] {
            assert!(tag.contains(needle), "过渡带滑块缺少属性 {needle}：{tag}");
        }
        // 滑块必须在 .row-side--range 里（宽度走既有 220px 规则）。
        let row_start = html[..tag_start].rfind("<div class=\"row").expect("过渡带所在行");
        let row = &html[row_start..tag_end];
        assert!(
            row.contains("class=\"row-side row-side--range\""),
            "滑块必须在 .row-side--range 容器里：{row}"
        );
        assert!(
            html.contains("id=\"lyrics-feather-val\""),
            "缺少数值文字 #lyrics-feather-val"
        );
        // 旧的 7 个胶囊按钮与容器必须删除干净。
        assert!(
            !html.contains("class=\"feather-opt\""),
            "旧的 .feather-opt 胶囊按钮应已删除"
        );
        assert!(
            !html.contains("class=\"feather-options\""),
            "旧的 .feather-options 容器应已删除"
        );
        // JS：input 实时吸附 + 同步 --p / 数值文字；change 才落盘（键名 lyrics_feather_percent）。
        let sync = html
            .find("function syncLyricsFeatherRange(")
            .expect("缺少 syncLyricsFeatherRange");
        let sync_end = sync + html[sync..].find("\n  }").expect("syncLyricsFeatherRange 缺少结束");
        let sync_block = &html[sync..sync_end];
        for needle in [
            "snapLyricsFeather(",
            "input.value = String(snapped)",
            "data-lyrics-feather",
            "lyricsFeatherVal.textContent",
            "paintRangeFill(",
        ] {
            assert!(sync_block.contains(needle), "syncLyricsFeatherRange 缺少 {needle}");
        }
        assert!(
            html.contains("lyricsFeatherRange.addEventListener('input'"),
            "缺少过渡带滑块的 input 绑定"
        );
        assert!(
            html.contains("lyricsFeatherRange.addEventListener('change'"),
            "缺少过渡带滑块的 change 绑定"
        );
        assert!(
            html.contains("postLyrics('lyrics_feather_percent', snapped)"),
            "change 必须走既有保存通道 lyrics_feather_percent"
        );
        // 页面吸附档位必须与后端完全一致（否则界面显示值 ≠ 落盘值）。
        let steps_prefix = "var LYRICS_FEATHER_STEPS = [";
        let steps_start = html.find(steps_prefix).expect("页面缺少 LYRICS_FEATHER_STEPS");
        let steps_rest = &html[steps_start + steps_prefix.len()..];
        let steps_list = &steps_rest[..steps_rest.find(']').expect("档位数组未闭合")];
        let js_steps: Vec<u8> = steps_list
            .split(',')
            .map(|item| item.trim().parse::<u8>().expect("档位应为整数"))
            .collect();
        assert_eq!(
            js_steps,
            LYRICS_FEATHER_STEPS.to_vec(),
            "页面吸附档位与后端 LYRICS_FEATHER_STEPS 不一致"
        );
        // 滑块能停的每个位置，页面吸附后都必须落在合法档位上（并列取小，与后端同规则）。
        for raw in (0..=50).step_by(5) {
            let snapped = snap_lyrics_feather_percent(i64::from(raw));
            assert!(
                LYRICS_FEATHER_STEPS.contains(&snapped),
                "滑块位置 {raw}% 吸附后不是合法档位：{snapped}"
            );
        }
        assert_eq!(snap_lyrics_feather_percent(25), 20);
        assert_eq!(snap_lyrics_feather_percent(35), 30);
        assert_eq!(snap_lyrics_feather_percent(40), 30);
        assert_eq!(snap_lyrics_feather_percent(45), 50);
    }

    fn css_prop(rule: &[(String, String)], prop: &str) -> Option<String> {
        rule.iter()
            .find(|(name, _)| name == prop)
            .map(|(_, value)| value.clone())
    }

    // ------------------------------------------------------------------
    // v2.2 独立评审 P2（HTML/CSS/JS 侧，2026-12-29）：
    // P2-1 次级控件按下反馈 / P2-4 暗色选中块 / P2-5 保存失败横幅 / P2-6 撤销条自动收起
    // ------------------------------------------------------------------

    fn normalize_css(text: &str) -> String {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// 取出 `text` 里按出现顺序排列的单引号字面量内容。
    fn js_single_quoted_literals(text: &str) -> Vec<String> {
        let bytes = text.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                let begin = i + 1;
                let mut j = begin;
                while j < bytes.len() && bytes[j] != b'\'' {
                    j += 1;
                }
                assert!(j < bytes.len(), "存在未闭合的单引号: {text}");
                out.push(text[begin..j].to_string());
                i = j + 1;
            } else {
                i += 1;
            }
        }
        out
    }

    /// 解析页面 JS 里的 `PRESS_FEEDBACK_FAMILIES`（运行时可点控件族清单），返回 `(name, sel)`。
    fn press_feedback_families() -> Vec<(String, String)> {
        let html = WEB_SETTINGS_HTML;
        let start = html
            .find("var PRESS_FEEDBACK_FAMILIES = [")
            .expect("缺少 PRESS_FEEDBACK_FAMILIES 声明");
        let rest = &html[start..];
        let end = rest.find("\n  ];").expect("缺少 PRESS_FEEDBACK_FAMILIES 结束");
        let block = &rest[..end];
        let mut out = Vec::new();
        for line in block.lines() {
            let trimmed = line.trim();
            if !trimmed.starts_with("{ name:") {
                continue;
            }
            let literals = js_single_quoted_literals(trimmed);
            assert_eq!(
                literals.len(),
                2,
                "PRESS_FEEDBACK_FAMILIES 条目应为 name + sel 两个字面量：{trimmed}"
            );
            out.push((literals[0].clone(), literals[1].clone()));
        }
        assert!(
            out.len() >= 22,
            "PRESS_FEEDBACK_FAMILIES 只解析到 {} 条（应为 11 原有 + 4 新增 + 6 按钮 + 开关）",
            out.len()
        );
        out
    }

    fn css_style_text() -> &'static str {
        let html = WEB_SETTINGS_HTML;
        let start = html.find("<style>").expect("缺少 <style>");
        let end = html[start..].find("</style>").expect("缺少 </style>") + start;
        &html[start + "<style>".len()..end]
    }

    /// 剥掉 CSS 注释（注释里的花括号不能参与规则扫描）。
    fn strip_css_comments(css: &str) -> String {
        let mut out = String::with_capacity(css.len());
        let mut rest = css;
        while let Some(open) = rest.find("/*") {
            out.push_str(&rest[..open]);
            let after = &rest[open + 2..];
            let close = after.find("*/").expect("CSS 注释未闭合");
            rest = &after[close + 2..];
        }
        out.push_str(rest);
        out
    }

    /// 把 `<style>` 摊平成 `(选择器列表, 声明文本)`：按 `{`…`}` 栈式扫描，
    /// 嵌套在 @media / @keyframes 里的规则各自成条。
    fn css_all_rules() -> Vec<(Vec<String>, String)> {
        let css = strip_css_comments(css_style_text());
        let mut out: Vec<(Vec<String>, String)> = Vec::new();
        let mut stack: Vec<(Vec<String>, String)> = Vec::new();
        let mut buf = String::new();
        for ch in css.chars() {
            match ch {
                '{' => {
                    let selectors = buf
                        .split(',')
                        .map(|part| part.trim().to_string())
                        .filter(|part| !part.is_empty())
                        .collect::<Vec<_>>();
                    stack.push((selectors, String::new()));
                    buf.clear();
                }
                '}' => {
                    if let Some((selectors, body)) = stack.pop() {
                        out.push((selectors, body));
                    }
                    buf.clear();
                }
                ';' => {
                    if let Some(frame) = stack.last_mut() {
                        frame.1.push(';');
                    }
                    buf.clear();
                }
                _ => {
                    buf.push(ch);
                    if let Some(frame) = stack.last_mut() {
                        frame.1.push(ch);
                    }
                }
            }
        }
        out
    }

    /// 选择器能否匹配到某个控件族：`family` 必须是选择器前缀，其后紧跟伪类 / 属性 / 组合符
    /// （`.btn` 不能匹配 `.btn-primary`，`.seg` 不能匹配 `.segmented`），且选择器带 `:active`。
    fn selector_matches_family(selector: &str, family: &str) -> bool {
        let selector = selector.trim();
        let Some(rest) = selector.strip_prefix(family) else {
            return false;
        };
        let boundary = rest.is_empty()
            || rest.starts_with(':')
            || rest.starts_with('[')
            || rest.starts_with(' ')
            || rest.starts_with('>')
            || rest.starts_with('+')
            || rest.starts_with('~');
        boundary && selector.contains(":active")
    }

    /// 取选择器的基础部分：去掉 `:active` 与 `:not(...)`。
    fn selector_base(selector: &str) -> String {
        let mut base = selector.trim().replace(":active", "");
        while let Some(start) = base.find(":not(") {
            let after = &base[start + 5..];
            let end = after.find(')').expect(":not(...) 未闭合");
            base = format!("{}{}", &base[..start], &after[end + 1..]);
        }
        base.trim().to_string()
    }

    fn parse_declarations(body: &str) -> Vec<(String, String)> {
        body.split(';')
            .filter_map(|decl| decl.split_once(':'))
            .map(|(prop, value)| (prop.trim().to_string(), value.trim().to_string()))
            .collect()
    }

    /// 取选择器列表里含 `selector` 的全部规则（按出现顺序），返回各自的声明列表。
    fn css_rules_for_selector(selector: &str) -> Vec<Vec<(String, String)>> {
        css_all_rules()
            .into_iter()
            .filter(|(selectors, _)| selectors.iter().any(|s| s == selector))
            .map(|(_, body)| parse_declarations(&body))
            .collect()
    }

    /// 取 `.app.theme-light` / `.app.theme-dark` 里某个 token 的值。
    fn theme_token(theme: &str, name: &str) -> String {
        let selector = format!(".app.theme-{theme}");
        let (_, body) = css_all_rules()
            .into_iter()
            .find(|(selectors, _)| selectors.contains(&selector))
            .unwrap_or_else(|| panic!("找不到主题 token 块 {selector}"));
        let declarations = parse_declarations(&body);
        css_prop(&declarations, name).unwrap_or_else(|| panic!("主题 {theme} 缺少 token {name}"))
    }

    /// 取 `rgba(r, g, b, a)` 里的 alpha（`.17` → 0.17）。
    fn rgba_alpha(value: &str) -> f64 {
        let inner = value
            .trim()
            .strip_prefix("rgba(")
            .and_then(|rest| rest.strip_suffix(')'))
            .unwrap_or_else(|| panic!("不是 rgba(...) 颜色: {value}"));
        let alpha = inner
            .split(',')
            .nth(3)
            .unwrap_or_else(|| panic!("rgba 缺少 alpha: {value}"));
        alpha
            .trim()
            .parse::<f64>()
            .unwrap_or_else(|_| panic!("rgba alpha 无法解析: {value}"))
    }

    #[test]
    fn v22_p2_segmented_chip_selected_block_uses_seg_thumb_token() {
        // 评审 P2-4：暗色下 `.segmented > .b9-chip.active` 选中块用的是 --card-bg（6.5% 白），
        // 与 §5.2「选中块 --seg-thumb」（暗色 17% 白）不一致，暗色里几乎看不出选中。
        let selected = ".segmented > .b9-chip.active";
        let rules = css_rules_for_selector(selected);
        assert!(!rules.is_empty(), "找不到 {selected} 规则");
        for rule in &rules {
            let background = css_prop(rule, "background").unwrap_or_else(|| panic!("{selected} 缺少 background"));
            assert_eq!(
                background, "var(--seg-thumb)",
                "{selected} 的 background 必须是 var(--seg-thumb)（当前 {background}）"
            );
        }
        // 同一个规则块也要覆盖 aria-checked="true"（键盘 / 无障碍状态）。
        let (selectors, _) = css_all_rules()
            .into_iter()
            .find(|(selectors, _)| selectors.iter().any(|s| s == selected))
            .expect("找不到 .segmented > .b9-chip.active 规则");
        assert!(
            selectors
                .iter()
                .any(|s| s == ".segmented > .b9-chip[aria-checked=\"true\"]"),
            "选中块规则必须同时覆盖 [aria-checked=\"true\"]: {selectors:?}"
        );
        // 防回退：单用的 .seg.active / .b9-chip.active 仍必须是 --seg-thumb。
        for selector in [".seg.active", ".b9-chip.active"] {
            let rules = css_rules_for_selector(selector);
            assert!(!rules.is_empty(), "找不到 {selector} 规则");
            for rule in &rules {
                let background = css_prop(rule, "background").unwrap_or_else(|| panic!("{selector} 缺少 background"));
                assert_eq!(
                    background, "var(--seg-thumb)",
                    "{selector} 的 background 被改成了 {background}"
                );
            }
        }
        // 改动在暗色里必须真的有效果：--seg-thumb 比 --card-bg 更不透明。
        let dark_thumb = rgba_alpha(&theme_token("dark", "--seg-thumb"));
        let dark_card = rgba_alpha(&theme_token("dark", "--card-bg"));
        assert!(
            dark_thumb > dark_card,
            "暗色 --seg-thumb({dark_thumb}) 应当比 --card-bg({dark_card}) 更不透明，否则改 token 没有可见效果"
        );
    }

    /// 取 `var(--token)` 里的 token 名；不是 `var(...)` 就返回 None。
    fn var_token(value: &str) -> Option<&str> {
        value.trim().strip_prefix("var(")?.strip_suffix(')').map(str::trim)
    }

    /// 颜色是否为不透明实色：`#RGB` / `#RRGGBB` / `#RRGGBBff` / `rgb(r, g, b)` / `rgba(..., 1)`。
    fn is_opaque_color(value: &str) -> bool {
        let value = value.trim();
        if let Some(hex) = value.strip_prefix('#') {
            if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
                return false;
            }
            return match hex.len() {
                3 | 6 => true,
                8 => hex[6..].eq_ignore_ascii_case("ff"),
                _ => false,
            };
        }
        if let Some(inner) = value.strip_prefix("rgb(").and_then(|rest| rest.strip_suffix(')')) {
            return inner.split(',').count() == 3;
        }
        if value.starts_with("rgba(") {
            return rgba_alpha(value) >= 0.999;
        }
        false
    }

    /// 颜色是否完全透明：`transparent` / `rgba(..., 0)` / `#RRGGBB00`。
    fn is_fully_transparent(value: &str) -> bool {
        let value = value.trim();
        if value == "transparent" {
            return true;
        }
        if value.starts_with("rgba(") {
            return rgba_alpha(value) <= 0.0;
        }
        if let Some(hex) = value.strip_prefix('#')
            && hex.len() == 8
        {
            return hex[6..].eq_ignore_ascii_case("00");
        }
        false
    }

    #[test]
    fn v22_p2_save_error_banner_has_opaque_backing_and_border() {
        // 评审 P2-5：保存失败横幅 sticky 叠在滚动内容上，底色只有 10% 红（--danger-soft），
        // 滚动后红字压在磁贴 / 标题上不清晰；边框是 transparent，也没有把它和背景分开的阴影。
        let selector = ".save-error-banner";
        let rules = css_rules_for_selector(selector);
        assert!(!rules.is_empty(), "找不到 {selector} 规则");
        for rule in &rules {
            let background = css_prop(rule, "background").expect("横幅缺少 background");
            for translucent in [
                "var(--danger-soft)",
                "var(--card-bg)",
                "var(--menu-bg)",
                "var(--win-bg)",
                "var(--side-bg)",
            ] {
                assert_ne!(background, translucent, "横幅底色不能直接用半透明 token：{background}");
            }
            let has_backdrop =
                css_prop(rule, "backdrop-filter").is_some() || css_prop(rule, "-webkit-backdrop-filter").is_some();
            let bg_token =
                var_token(&background).unwrap_or_else(|| panic!("横幅底色应通过主题 token 给出（当前 {background}）"));
            let mut opaque = true;
            for theme in ["light", "dark"] {
                let value = theme_token(theme, bg_token);
                assert!(
                    !value.contains("--card-bg") && !value.contains("--danger-soft"),
                    "主题 {theme} 的 {bg_token}={value} 不能靠半透明 token 叠出来"
                );
                opaque = opaque && is_opaque_color(&value);
            }
            assert!(
                opaque || has_backdrop,
                "横幅必须有不透明实底或 backdrop-filter（当前 {background}）"
            );

            let border = css_prop(rule, "border").expect("横幅缺少 border");
            assert!(
                !border.contains("transparent"),
                "横幅边框不能再是 transparent：{border}"
            );
            let border_token = border
                .split_whitespace()
                .nth(2)
                .and_then(var_token)
                .unwrap_or_else(|| panic!("横幅边框颜色应通过主题 token 给出：{border}"));
            for theme in ["light", "dark"] {
                let value = theme_token(theme, border_token);
                assert!(
                    !is_fully_transparent(&value),
                    "主题 {theme} 的 {border_token}={value} 完全透明"
                );
                let alpha = rgba_alpha(&value);
                assert!(
                    (0.15..=0.6).contains(&alpha),
                    "主题 {theme} 的 {border_token} alpha={alpha} 应在可见但不过重的范围内"
                );
            }

            let shadow = css_prop(rule, "box-shadow").expect("横幅缺少 box-shadow");
            assert_ne!(shadow, "none", "横幅缺少把它和背景分开的阴影");
            if let Some(token) = var_token(&shadow) {
                for theme in ["light", "dark"] {
                    let value = theme_token(theme, token);
                    assert!(
                        value.contains("rgba("),
                        "主题 {theme} 的 {token}={value} 应是带透明度的阴影"
                    );
                }
            }

            assert_eq!(
                css_prop(rule, "position").as_deref(),
                Some("sticky"),
                "横幅应保持 sticky（实底后不再怕叠在内容上）"
            );
        }
        // 既有钩子 / 规则一个都不能删（rv-savefail-probe2.mjs 依赖 banner.hidden 与 #save-error-retry）。
        for needle in [
            "id=\"save-error-banner\"",
            "id=\"save-error-detail\"",
            "id=\"save-error-retry\"",
            ".save-error-banner[hidden] { display: none; }",
            "#save-error-detail { color: var(--danger); opacity: .82; }",
            ".save-error-copy strong { font-size: 13px; font-weight: 600; color: var(--danger); }",
        ] {
            assert!(WEB_SETTINGS_HTML.contains(needle), "既有钩子 / 规则被删: {needle}");
        }
        let retry = css_rules_for_selector(".save-error-banner .save-error-retry");
        assert!(!retry.is_empty(), "缺少重试按钮规则");
        assert_eq!(
            css_prop(&retry[0], "color").as_deref(),
            Some("var(--danger)"),
            "重试按钮红字规则被改"
        );
    }

    /// 取内联脚本里从 `needle` 开始、到 `end_marker` 为止的片段。
    fn js_slice_from(needle: &str, end_marker: &str) -> String {
        let html = WEB_SETTINGS_HTML;
        let start = html
            .find(needle)
            .unwrap_or_else(|| panic!("缺少 JS 片段起点: {needle}"));
        let rest = &html[start..];
        let end = rest
            .find(end_marker)
            .unwrap_or_else(|| panic!("JS 片段没有结束标记 {end_marker}: {needle}"));
        rest[..end].to_string()
    }

    /// 取内联脚本里某个 2 空格缩进函数的函数体（到第一个行首 `}` 为止）。
    fn js_function_body(name: &str) -> String {
        js_slice_from(&format!("function {name}("), "\n  }")
    }

    #[test]
    fn v22_p2_undo_bar_auto_hides_after_undo_and_on_page_switch() {
        // 评审 P2-6：撤销完成后提示条（「已撤销恢复默认，设置已还原」，available=false）
        // 此前会一直常驻到用户手动点「关闭」。
        let html = WEB_SETTINGS_HTML;

        // ① 自动收起延迟：可读常量，且在 2000–3000 ms 之间。
        let decl = html
            .find("var UNDO_AUTO_HIDE_MS = ")
            .expect("缺少 UNDO_AUTO_HIDE_MS 常量");
        let decl_rest = &html[decl..];
        let decl_end = decl_rest.find(';').expect("UNDO_AUTO_HIDE_MS 声明未结束");
        let delay = decl_rest[..decl_end]
            .rsplit('=')
            .next()
            .expect("UNDO_AUTO_HIDE_MS 缺少取值")
            .trim()
            .parse::<u64>()
            .unwrap_or_else(|_| panic!("UNDO_AUTO_HIDE_MS 不是整数毫秒：{}", &decl_rest[..decl_end]));
        assert!(
            (2000..=3000).contains(&delay),
            "自动收起延迟 {delay}ms 应在 2000–3000ms 之间"
        );

        // ② applyResetUndo：任何新通知先清旧定时器；available=false 才启动自动收起。
        let apply = js_function_body("applyResetUndo");
        assert!(
            apply.contains("clearUndoAutoHide();"),
            "applyResetUndo 必须先清掉旧定时器，避免旧 timer 把新条子藏掉：{apply}"
        );
        assert!(
            apply.contains("if (!info.available) scheduleUndoAutoHide(bar);"),
            "只有 available=false（已撤销完成）才启动自动收起定时器：{apply}"
        );
        assert!(
            apply.contains("undoHiddenSeq") && apply.contains("seq === undoHiddenSeq"),
            "已收起的通知序号必须被记住，避免后续 state 回放把同一条通知重新顶出来：{apply}"
        );
        assert!(
            apply.contains("bar.setAttribute('data-available', info.available ? 'true' : 'false');"),
            "data-available 标记必须保留（自动收起与切页收起都靠它判断）：{apply}"
        );

        // ③ 定时器：延迟走常量；回调只收起「已撤销完成」的条子；清定时器要复位变量。
        let schedule = js_function_body("scheduleUndoAutoHide");
        assert!(
            schedule.contains("clearUndoAutoHide();"),
            "重新启动定时器前必须清掉旧定时器：{schedule}"
        );
        assert!(
            schedule.contains("setTimeout(") && schedule.contains("UNDO_AUTO_HIDE_MS"),
            "自动收起必须用 setTimeout + UNDO_AUTO_HIDE_MS：{schedule}"
        );
        assert!(
            schedule.contains("hideCompletedUndoBar();"),
            "定时器回调必须走 hideCompletedUndoBar（只收已完成的条子）：{schedule}"
        );
        let clear = js_function_body("clearUndoAutoHide");
        assert!(
            clear.contains("clearTimeout(undoAutoHideTimer)") && clear.contains("undoAutoHideTimer = 0;"),
            "clearUndoAutoHide 必须 clearTimeout 并把变量复位：{clear}"
        );

        // ②-b 真实窗口每约 1 s 广播一次 state（diagnostics），会以同一个 seq 重复调用 applyResetUndo；
        // 同一通知的 state 回放不得重置 2.8 s 计时器，否则自动收起在真实窗口里永远不会到点。
        assert!(
            html.contains("var undoAutoHideSeq = 0;"),
            "缺少 undoAutoHideSeq：需要记住已排定自动收起的通知序号"
        );
        assert!(
            apply.contains("var pendingSameNotice = !info.available && undoAutoHideTimer && undoAutoHideSeq === seq;")
                && apply.contains("if (!pendingSameNotice) clearUndoAutoHide();"),
            "applyResetUndo 必须先判断「同一通知仍在等待自动收起」再决定是否清计时器：{apply}"
        );
        assert!(
            schedule.contains("if (undoAutoHideTimer && undoAutoHideSeq === seq) return;"),
            "scheduleUndoAutoHide 遇到同一通知 seq 的重放必须早退、不重排计时：{schedule}"
        );
        assert!(
            schedule.contains("undoAutoHideSeq = seq;"),
            "scheduleUndoAutoHide 必须记下正在计时的通知序号：{schedule}"
        );
        assert!(
            clear.contains("undoAutoHideSeq = 0;"),
            "clearUndoAutoHide 必须复位 undoAutoHideSeq：{clear}"
        );

        // ④ hideCompletedUndoBar：只收 data-available=false 的条子，记录序号并清定时器。
        let hide = js_function_body("hideCompletedUndoBar");
        assert!(
            hide.contains("data-available") && hide.contains("'false'"),
            "只允许收起「已撤销完成」的条子（仍可撤销的条子必须留着）：{hide}"
        );
        assert!(hide.contains("bar.hidden = true;"), "收起必须写 bar.hidden：{hide}");
        assert!(hide.contains("undoHiddenSeq = seq;"), "收起时必须记住通知序号：{hide}");
        assert!(hide.contains("clearUndoAutoHide();"), "收起时必须清掉定时器：{hide}");

        // ⑤ 手动关闭：仍然可用，且清定时器。
        let dismiss = js_slice_from(
            "document.getElementById('dismiss-reset-undo').addEventListener('click', function (event) {",
            "\n  });",
        );
        assert!(
            dismiss.contains("clearUndoAutoHide();"),
            "手动关闭必须清掉自动收起定时器：{dismiss}"
        );
        assert!(
            dismiss.contains("post({ type: 'dismiss_reset_undo'"),
            "手动关闭仍必须发送 dismiss_reset_undo：{dismiss}"
        );

        // ⑥ 切页：已完成的提示条立刻收起。
        let navigate = js_function_body("navigate");
        assert!(
            navigate.contains("hideCompletedUndoBar();"),
            "切页时必须立刻收起已撤销完成的提示条：{navigate}"
        );

        // ⑦ 既有钩子 / 快照字段都还在。
        for id in [
            "undo-reset-bar",
            "undo-reset-button",
            "dismiss-reset-undo",
            "undo-reset-text",
        ] {
            assert!(html.contains(&format!("id=\"{id}\"")), "撤销条既有钩子被删: {id}");
        }
        assert!(
            html.contains("resetUndoBarVisible:"),
            "snapshot 的 resetUndoBarVisible 字段被删"
        );
    }

    /// v2.4.0 真透明：设置窗接入合成底板（路线 A）→ Accent（路线 B）→ 实色降级链。
    #[test]
    fn v24_settings_backdrop_uses_composition_route() {
        let src = include_str!("web_settings.rs");
        // 只检查生产代码（`mod tests` 之前），避免自引用（测试里的 `gone` 列表）。
        let cut = src.find("mod tests {").expect("测试模块标记");
        let production = &src[..cut];
        let src = production;
        assert!(src.contains("WS_EX_APPWINDOW | WS_EX_NOREDIRECTIONBITMAP"));
        assert!(src.contains("crate::composition::CompositionBackdrop::attach(hwnd, mode, theme_dark)"));
        assert!(src.contains("fn attach_backdrop(hwnd: HWND, mode: SettingsBackdrop, theme_dark: bool) -> Backdrop"));
        assert!(src.contains("fn sync_backdrop(&mut self)"));
        assert!(src.contains("fn resize_backdrop(&mut self)"));
        assert!(src.contains("\"backdrop_route\": backdrop_route_static()"));
        // 旧抓屏 / DWM 亚克力管线必须删除（方案 4.5 删除清单）。
        for gone in [
            "start_live_backdrop",
            "start_backdrop_capture",
            "WM_APP_BACKDROP",
            "WM_APP_LIVE_BACKDROP",
            "WM_ENTERSIZEMOVE",
            "SetWindowDisplayAffinity",
            "WDA_EXCLUDEFROMCAPTURE",
            "capture_rgb",
            "DWMSBT_TRANSIENTWINDOW",
            "DWMWA_SYSTEMBACKDROP_TYPE",
            "native_backdrop_supported",
            "apply_window_backdrop",
            "backdrop_stat",
            "flush_live_backdrop",
        ] {
            assert!(!src.contains(gone), "web_settings.rs 不得再包含旧底图管线符号 {gone}");
        }
        let comp = include_str!("composition.rs");
        let comp_no_ws: String = comp.chars().filter(|c| !c.is_whitespace() && *c != ',').collect();
        for needed in [
            "DWMWA_USE_HOSTBACKDROPBRUSH",
            "CreateDesktopWindowTarget(hwnd, false)",
            "CreateHostBackdropBrush()",
            "CreateColorBrushWithColor(Color { A: 0, R: 0, G: 0, B: 0 })",
            "CreateColorBrushWithColor(Color { A: 0xFF, R: r, G: g, B: b })",
            "InsertAtTop",
            "CreateDispatcherQueueController",
        ] {
            // cargo fmt 可能把结构体字面量拆成多行并补尾逗号；比较时忽略空白与逗号，避免断言被格式化误伤。
            let needle: String = needed.chars().filter(|c| !c.is_whitespace() && *c != ',').collect();
            assert!(comp_no_ws.contains(&needle), "composition.rs 缺少 {needed}");
        }
        // Step 0 探针结论：HostBackdropBrush 已是系统模糊背景（σ≈28px），玻璃 = 0px 零模糊透明；
        // 不再依赖 Win2D GaussianBlurEffect / 内嵌 Win2D 运行时。
        assert!(!comp.contains("GaussianBlur"));
        assert!(!comp.contains("Microsoft.Graphics.Canvas"));
    }

    #[test]
    fn v24_backdrop_route_static_maps_names() {
        set_backdrop_route_static("composition");
        assert_eq!(backdrop_route_static(), "composition");
        set_backdrop_route_static("accent");
        assert_eq!(backdrop_route_static(), "accent");
        set_backdrop_route_static("solid");
        assert_eq!(backdrop_route_static(), "solid");
        set_backdrop_route_static("anything-else");
        assert_eq!(backdrop_route_static(), "solid");
        set_backdrop_route_static("composition");
    }

    /// v2.4.0 真透明：页面不再有截图 canvas / 帧解码 / backdrop_stat；改为只切染色档并明示降级。
    #[test]
    fn v24_embedded_html_has_no_capture_canvas_and_shows_degrade_notice() {
        let html = WEB_SETTINGS_HTML;
        for gone in [
            "win-backdrop",
            "has-backdrop",
            "backdrop-native",
            "decodeBackdropBitmap",
            "applyBackdrop(",
            "applyBackdropView",
            "backdrop_stat",
            "pendingBackdropUrl",
            "backdropView",
            "native_backdrop",
            "backdropModeButtons",
            "wireB9Radio(backdropModeButtons",
        ] {
            assert!(!html.contains(gone), "页面不得再保留旧底图 canvas / 帧解码逻辑：{gone}");
        }
        for needed in [
            "id=\"backdrop-degrade-banner\"",
            "id=\"backdrop-degrade-text\"",
            "function applyBackdropRoute(",
            "message.backdrop_route",
            "backdrop-degraded",
            ".app.theme-light.backdrop-glass",
            ".app.theme-dark.backdrop-glass",
            ".app.theme-light.backdrop-frosted",
            ".app.theme-dark.backdrop-frosted",
            ".app.theme-light.backdrop-opaque",
            ".app.theme-dark.backdrop-opaque",
            "data-settings-backdrop=\"glass\"",
            "data-settings-backdrop=\"frosted\"",
            "data-settings-backdrop=\"opaque\"",
            // v2.5.1：设置窗口背景改为三张 tile 卡片（.tile.backdrop-card），绑定走 backdropCards /
            // selectBackdrop，不再走旧 segmented 的 wireB9Radio；点击仍发 set settings_backdrop。
            "class=\"tile backdrop-card\"",
            "backdropCards",
            "selectBackdrop(",
            "key: 'settings_backdrop'",
        ] {
            assert!(html.contains(needed), "页面缺少 {needed}");
        }
        // html / body 必须透明（旧版写死 #1C1C20 会退回黑底）。
        assert!(html.contains(
            "html, body { width: 100%; height: 100%; margin: 0; padding: 0; overflow: hidden; background: transparent; }"
        ));
        assert!(!html.contains("html { background: #1C1C20; }"));
        // 三档遮罩只用页面自绘染色层，不引入 backdrop-filter。
        let a = html.find(".app.theme-light.backdrop-glass {").expect("三档遮罩");
        let b = html
            .find("/* ---------------- titlebar ---------------- */")
            .expect("titlebar 标记");
        assert!(a < b, "三档遮罩块必须在 titlebar 之前");
        let mask = &html[a..b];
        assert!(!mask.contains("backdrop-filter:"));
    }

    /// 用户明确要求“玻璃档位的染色删了”：玻璃档窗口底、顶部遮罩与浅色文字白晕全部为 0，
    /// 只保留侧栏 / 卡片 / 输入框 / 按钮这些内容托盘；磨砂档的系统模糊仍保留。
    #[test]
    fn v24_glass_settings_has_zero_window_tint_while_trays_hold_text() {
        for (theme, min_side, min_card) in [("light", 0.78, 0.88), ("dark", 0.78, 0.86)] {
            let selector = format!(".app.theme-{theme}.backdrop-glass");
            let rules = css_rules_for_selector(&selector);
            assert_eq!(rules.len(), 1, "{selector} 应恰好有一条玻璃 token 规则");
            let decls = &rules[0];
            let win = rgba_alpha(&css_prop(decls, "--win-bg").expect("玻璃档缺少 --win-bg"));
            let side = rgba_alpha(&css_prop(decls, "--side-bg").expect("玻璃档缺少 --side-bg"));
            let card = rgba_alpha(&css_prop(decls, "--card-bg").expect("玻璃档缺少 --card-bg"));
            assert_eq!(win, 0.0, "{theme} 玻璃档窗口染色必须为 0，不能再叠任何白/黑底");
            assert!(side >= min_side, "{theme} 玻璃档侧栏 {side} 过低，背景字会穿过导航");
            assert!(card >= min_card, "{theme} 玻璃档卡片 {card} 过低，背景字会穿过设置项");
            let field = rgba_alpha(&css_prop(decls, "--field-bg").expect("玻璃档缺少 --field-bg"));
            assert!(
                field >= 0.70 || theme == "dark",
                "{theme} 玻璃档输入框 {field} 过低，搜索框会透出背景字"
            );
        }

        for selector in [
            ".app.theme-light.backdrop-glass::before",
            ".app.theme-dark.backdrop-glass::before",
        ] {
            assert!(
                css_rules_for_selector(selector).is_empty(),
                "{selector} 不应存在：玻璃档不能再叠顶部遮罩"
            );
        }
        assert!(
            css_rules_for_selector(".app.theme-light.backdrop-glass .page-head h1").is_empty(),
            "浅色玻璃不应再叠加白色文字光晕"
        );
    }

    /// 用户反馈右上角三个按钮仍偏浅：浅色主题直接用纯黑 #000000，只改颜色，不加粗。
    #[test]
    fn v24_window_controls_use_pure_black_without_thickening() {
        let rules = css_rules_for_selector(".wc");
        let color = rules
            .iter()
            .find_map(|decls| css_prop(decls, "color"))
            .expect(".wc 缺少 color");
        assert_eq!(color, "var(--wc-color)", "窗口按钮应使用独立的纯黑/纯白控制色");
        assert_eq!(theme_token("light", "--wc-color"), "#000000", "浅色主题按钮必须是纯黑");
        assert_eq!(theme_token("dark", "--wc-color"), "#ffffff", "深色主题按钮保持纯白");
        let svg = css_rules_for_selector(".wc svg");
        let stroke = svg
            .iter()
            .find_map(|decls| css_prop(decls, "stroke-width"))
            .expect(".wc svg 缺少 stroke-width");
        assert_eq!(stroke, "1.5", "只改颜色，不擅自加粗图标");
    }

    #[test]
    fn v27_media_sources_set_roundtrips_normalizes_and_rejects_without_mutation() {
        let mut config = meowody_core::Config::default();
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_selection", &json!("latest")),
            Ok(())
        );
        assert_eq!(config.media_sources.selection, SourceSelectionMode::LatestSession);
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_preferred_source", &json!("  Spotify.EXE ")),
            Ok(())
        );
        assert_eq!(
            config.media_sources.selection,
            SourceSelectionMode::PreferredApplication {
                source_id: "spotify".to_string()
            }
        );
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_manual_source", &json!(" CloudMusic.exe ")),
            Ok(())
        );
        assert_eq!(config.media_sources.manual_source.as_deref(), Some("cloudmusic"));
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_whitelist_enabled", &json!(true)),
            Ok(())
        );
        assert_eq!(
            apply_media_sources_set(
                &mut config,
                "media_sources_allowed_sources",
                &json!(["Spotify.exe", "cloudmusic", "spotify", " ", "CloudMusic"])
            ),
            Ok(())
        );
        assert_eq!(
            config.media_sources.allowed_sources,
            vec!["cloudmusic".to_string(), "spotify".to_string()]
        );
        // 明确切换选择模式会清除手选；从非 preferred 切回 preferred 时来源为空，需要重新指定。
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_selection", &json!("automatic")),
            Ok(())
        );
        assert_eq!(config.media_sources.selection, SourceSelectionMode::Automatic);
        assert_eq!(config.media_sources.manual_source, None);
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_selection", &json!("preferred")),
            Ok(())
        );
        assert_eq!(
            config.media_sources.selection,
            SourceSelectionMode::PreferredApplication {
                source_id: String::new()
            }
        );
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_preferred_source", &json!("spotify")),
            Ok(())
        );
        assert_eq!(
            config.media_sources.selection,
            SourceSelectionMode::PreferredApplication {
                source_id: "spotify".to_string()
            }
        );
        // 非空手选保存归一化标识；清空优先应用会回到自动并清除手选。
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_manual_source", &json!("cloudmusic")),
            Ok(())
        );
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_preferred_source", &json!("")),
            Ok(())
        );
        assert_eq!(config.media_sources.selection, SourceSelectionMode::Automatic);
        assert_eq!(config.media_sources.manual_source, None);

        let before = config.media_sources.clone();
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_manual_source", &json!(42)),
            Err("not_a_string")
        );
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_allowed_sources", &json!("spotify")),
            Err("not_an_array")
        );
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_allowed_sources", &json!([1])),
            Err("not_a_string")
        );
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_whitelist_enabled", &json!("yes")),
            Err("not_a_bool")
        );
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_selection", &json!("bogus")),
            Err("unknown_value")
        );
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_other", &json!(1)),
            Err("unknown_key")
        );
        let too_long = "a".repeat(MEDIA_SOURCE_MAX_LEN + 1);
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_manual_source", &json!(too_long)),
            Err("source_too_long")
        );
        let too_many = serde_json::Value::Array(vec![json!("spotify"); MEDIA_SOURCE_MAX_ENTRIES + 1]);
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_allowed_sources", &too_many),
            Err("too_many_sources")
        );
        assert_eq!(config.media_sources, before);
        // 清空手选只清除手选，不改选择模式与白名单。
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_manual_source", &json!("cloudmusic")),
            Ok(())
        );
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_manual_source", &json!("")),
            Ok(())
        );
        assert_eq!(config.media_sources.manual_source, None);
        assert_eq!(config.media_sources.selection, SourceSelectionMode::Automatic);
        assert!(config.media_sources.whitelist_enabled);
    }

    #[test]
    fn v27_media_sources_reset_restores_defaults() {
        let mut config = meowody_core::Config::default();
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_preferred_source", &json!("spotify")),
            Ok(())
        );
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_whitelist_enabled", &json!(true)),
            Ok(())
        );
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_allowed_sources", &json!(["spotify"])),
            Ok(())
        );
        assert_eq!(
            apply_media_sources_set(&mut config, "media_sources_manual_source", &json!("cloudmusic")),
            Ok(())
        );
        assert_eq!(page_reset_label("media_sources"), Some("播放来源"));
        assert!(reset_media_sources_page(&mut config));
        assert_eq!(config.media_sources, meowody_core::MediaSourcesConfig::default());
        assert!(!reset_media_sources_page(&mut config));
    }

    #[test]
    fn v27_media_sources_state_exposes_config_candidates_and_html_ui() {
        let mut config = meowody_core::Config::default();
        config.media_sources.selection = SourceSelectionMode::PreferredApplication {
            source_id: "spotify".to_string(),
        };
        config.media_sources.whitelist_enabled = true;
        config.media_sources.allowed_sources = vec!["spotify".to_string()];
        config.media_sources.manual_source = Some("cloudmusic".to_string());
        let meta_json = Meta {
            hwnd: 0,
            created: Instant::now(),
            runtime_version: "test".to_string(),
            debug_port: None,
            theme_dark: false,
        };
        let ui_meta = crate::settings::SettingsUiMeta {
            media_sources: crate::settings::MediaSourcesUiMeta {
                candidates: vec![crate::settings::SourceUiCandidate {
                    key: "key-1".to_string(),
                    source_id: "cloudmusic".to_string(),
                    source_app_id: "cloudmusic.exe".to_string(),
                    title: "Song \"A\"".to_string(),
                    artist: "Artist".to_string(),
                    playing: true,
                    recovering: false,
                    allowed: false,
                    selected: false,
                }],
                selected_key: None,
                manual: true,
                manual_source: Some("cloudmusic".to_string()),
                waiting_manual: true,
            },
            ..Default::default()
        };
        let text = build_state_json_with_diagnostics(
            &config,
            &meta_json,
            false,
            false,
            &SaveState::Saved,
            "ready",
            "",
            Path::new(r"C:\Users\Tester\AppData\Local\Meowody\logs"),
            &undo_state_json(None, None, 0),
            &ui_meta,
        );
        let value: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        assert_eq!(value["config"]["media_sources_selection"], "preferred");
        assert_eq!(value["config"]["media_sources_preferred_source"], "spotify");
        assert_eq!(value["config"]["media_sources_whitelist_enabled"], true);
        assert_eq!(value["config"]["media_sources_allowed_sources"][0], "spotify");
        assert_eq!(value["config"]["media_sources_manual_source"], "cloudmusic");
        let sources = &value["meta"]["media_sources"];
        assert_eq!(sources["selected_key"], serde_json::Value::Null);
        assert_eq!(sources["manual"], true);
        assert_eq!(sources["manual_source"], "cloudmusic");
        assert_eq!(sources["waiting_manual"], true);
        let candidate = &sources["candidates"][0];
        assert_eq!(candidate["key"], "key-1");
        assert_eq!(candidate["source_id"], "cloudmusic");
        assert_eq!(candidate["source_app_id"], "cloudmusic.exe");
        assert_eq!(candidate["title"], "Song \"A\"");
        assert_eq!(candidate["artist"], "Artist");
        assert_eq!(candidate["playing"], true);
        assert_eq!(candidate["recovering"], false);
        assert_eq!(candidate["allowed"], false);
        assert_eq!(candidate["selected"], false);

        for needle in [
            r#"data-page="media_sources""#,
            r#"id="source-preferred-button""#,
            r#"id="source-preferred-menu""#,
            r#"id="source-manual-button""#,
            r#"id="source-manual-menu""#,
            r#"id="source-whitelist-enabled""#,
            r#"id="source-whitelist-list""#,
            r#"id="source-candidates-list""#,
            "data-source-whitelist",
            "applyMediaSources",
            "media_sources_manual_source",
            "renderSourceCandidates",
            "renderSourceMenus",
            "renderSourceWhitelist",
            "wireSourceMenu",
        ] {
            assert!(
                WEB_SETTINGS_HTML.contains(needle),
                "设置页 HTML 缺少播放来源契约：{needle}"
            );
        }
        for absent in [
            r#"id="source-preferred-input""#,
            r#"id="source-manual-input""#,
            r#"id="source-whitelist-input""#,
            r#"id="source-preferred-apply""#,
            r#"id="source-manual-apply""#,
            r#"id="source-whitelist-apply""#,
            r#"id="source-mode-description""#,
            "当前策略说明",
            "data-source-action",
        ] {
            assert!(
                !WEB_SETTINGS_HTML.contains(absent),
                "设置页仍包含已删除的播放来源控件：{absent}"
            );
        }
        let start = WEB_SETTINGS_HTML
            .find(r#"<section class="page" data-page="media_sources""#)
            .expect("播放来源页存在");
        let end = WEB_SETTINGS_HTML[start..]
            .find("<!-- ================= 诊断")
            .expect("播放来源页后接诊断页")
            + start;
        let section = &WEB_SETTINGS_HTML[start..end];
        for absent in ["<textarea", r#"class="desc""#, r#"class="footnote""#, "当前策略说明"] {
            assert!(!section.contains(absent), "播放来源页仍包含输入或说明小字：{absent}");
        }
    }
}
