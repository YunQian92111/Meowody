// SPDX-License-Identifier: GPL-3.0-only
//! `glass_menu`（媒体条右键菜单）与 `tray_menu`（托盘菜单）共用的菜单脚手架。
//!
//! 两个菜单各自持有独立的窗口类、会话槽、输入队列、钩子与计时器（各一个
//! [`MenuRuntime`]），但下列菜单无关逻辑共用同一份实现：
//! 输入事件类型、计时与动效（alpha / offset / ease）、预乘 alpha 缩放、
//! 会话清理与收尾、低级鼠标 / 键盘钩子、窗口过程、环境探测与首帧呈现。

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::time::{Duration, Instant};

use crate::composition::{CompositionBackdrop, apply_accent};
use crate::wait::{begin_high_resolution_timers, end_high_resolution_timers};
use tracing::info;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateRoundRectRgn, EndPaint, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    PAINTSTRUCT, SetWindowRgn,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VIRTUAL_KEY, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, HHOOK, HWND_TOPMOST,
    IDC_ARROW, KBDLLHOOKSTRUCT, KillTimer, LoadCursorW, MA_NOACTIVATE, MSLLHOOKSTRUCT, PostMessageW, RegisterClassExW,
    SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetTimer,
    SetWindowPos, SetWindowsHookExW, ShowWindow, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WINDOW_EX_STYLE,
    WM_APP, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
    WM_MBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
    WM_TIMER, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASS_STYLES, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use crate::glass_menu::paint;
use crate::glass_menu::{Effect, Layout, OFF_X, OFF_Y};
use meowody_core::config::SettingsBackdrop;

// ===========================================================================
// 时间常量 / 虚拟键码
// ===========================================================================

/// 打开动效时长（毫秒；v2.2 §3.8：220ms）。
pub(crate) const OPEN_MS: f32 = 220.0;
/// 关闭动效时长（毫秒）。
pub(crate) const CLOSE_MS: f32 = 100.0;
/// Reduced 档：纯 alpha 淡入 100ms / 淡出 80ms，无位移。
pub(crate) const REDUCED_OPEN_MS: f32 = 100.0;
pub(crate) const REDUCED_CLOSE_MS: f32 = 80.0;
/// 打开时上浮的位移量（逻辑像素；右键 +3 → 0，托盘反向 -3 → 0）。
pub(crate) const OPEN_RISE: f32 = 3.0;
/// 光标与菜单的间距（逻辑像素）。
pub(crate) const CURSOR_GAP: f32 = 8.0;
/// 打开期间轮询模型状态的节拍（毫秒）。
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// v2.4：菜单面板圆角半径（逻辑像素；与 `paint.rs` 面板 SDF 的 `16.0` 保持一致）。
pub(crate) const MENU_RADIUS_LOGICAL: f32 = 16.0;

/// 钩子 → 窗口：有新输入待处理。
pub(crate) const WM_APP_INPUT: u32 = WM_APP + 1;

/// v2.4：兄弟底板窗的窗口类名（空背景刷，仅承载路线 A / B 的底板）。
const BACKDROP_CLASS_NAME: PCWSTR = w!("Meowody.MenuBackdrop");
static BACKDROP_CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);

/// 虚拟键（与 `KBDLLHOOKSTRUCT.vkCode` 同值）。
pub(crate) const KEY_ESCAPE: u32 = 0x1B;
pub(crate) const KEY_TAB: u32 = 0x09;
pub(crate) const KEY_RETURN: u32 = 0x0D;
pub(crate) const KEY_SPACE: u32 = 0x20;
pub(crate) const KEY_LEFT: u32 = 0x25;
pub(crate) const KEY_UP: u32 = 0x26;
pub(crate) const KEY_RIGHT: u32 = 0x27;
pub(crate) const KEY_DOWN: u32 = 0x28;
pub(crate) const KEY_END: u32 = 0x23;
pub(crate) const KEY_HOME: u32 = 0x24;
/// 内部伪键码：Shift+Tab（永不与 OS 虚拟键码 0..=255 冲突）。
pub(crate) const KEY_TAB_BACK: u32 = u32::MAX;

// ===========================================================================
// 输入事件 / 关闭原因
// ===========================================================================

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum InputKind {
    Move,
    LDown,
    LUp,
    RDown,
    RUp,
    MDown,
    MUp,
    XDown,
    XUp,
    /// 菜单关心的按键（虚拟键码，见 `KEY_*` / `KEY_TAB_BACK`）。
    Key(u32),
    /// Shift+Tab：与 `Key(KEY_TAB_BACK)` 等价（两个菜单历史上各用其中一种编码）。
    KeyBackTab,
    /// 松开按键：用于复位 Space / ← / → 的长按 latch。
    KeyUp(u32),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct InputEvent {
    pub(crate) kind: InputKind,
    pub(crate) x: i32,
    pub(crate) y: i32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CloseReason {
    Escape,
    Outside,
    Cancel,
    Deactivate,
    Item(usize),
}

/// 关闭动效进行中：`select` 为 `Some(i)` 表示这是「选中第 i 项」的收尾。
#[derive(Clone, Copy, Debug)]
pub(crate) struct Closing {
    pub(crate) select: Option<usize>,
    pub(crate) started: Instant,
    /// v2.1：关闭首帧 = 采样时实际 alpha / 位移（不反向跳回 100%）。
    pub(crate) from_alpha: f32,
    pub(crate) from_offset_px: i32,
}

// ===========================================================================
// 纯几何 / 计时 / 动效工具
// ===========================================================================

pub(crate) fn pt_in_rect(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// P5 显示同步：菜单动画期定时器周期由显示器刷新率决定（60Hz→16ms、165Hz→6ms、240Hz→4ms）；
/// 稳定期仍 50ms 低功耗轮询。SetTimer 需要 [`begin_high_resolution_timers`] 提供 1ms 粒度。
pub(crate) fn menu_tick_ms(
    tier: meowody_core::appearance::MotionTier,
    opened_done: bool,
    closing: bool,
    refresh_hz: u32,
) -> u32 {
    if tier != meowody_core::appearance::MotionTier::Instant && (!opened_done || closing) {
        let hz = refresh_hz.clamp(30, 360);
        (1000 / hz).clamp(4, 16)
    } else {
        50
    }
}

pub(crate) fn begin_high_res_timers() {
    begin_high_resolution_timers();
}

pub(crate) fn end_high_res_timers() {
    end_high_resolution_timers();
}

/// v2.1 §4.6：指针按下后移出该项热区不超过 10 Epx 仍保持 pressed / 允许提交。
pub(crate) fn press_within_hysteresis(layout: &Layout, win_x: i32, win_y: i32, item: usize, sx: i32, sy: i32) -> bool {
    let Some(r) = layout.hits.get(item) else {
        return false;
    };
    let lx = (sx - win_x) as f32 / layout.scale - OFF_X;
    let ly = (sy - win_y) as f32 / layout.scale - OFF_Y;
    let h = 10.0;
    lx >= r.x - h && lx <= r.x + r.w + h && ly >= r.y - h && ly <= r.y + r.h + h
}

/// v2.1 §4.6：鼠标移动量达到 4 Epx 才更新 hover / last_input（忽略 1px 手抖）。
pub(crate) fn mouse_move_exceeds_threshold(layout: &Layout, prev: POINT, cur: POINT) -> bool {
    let dx = (cur.x - prev.x) as f32 / layout.scale;
    let dy = (cur.y - prev.y) as f32 / layout.scale;
    dx * dx + dy * dy >= 4.0 * 4.0
}

pub(crate) fn progress_between(start: Instant, now: Instant, dur_ms: f32) -> f32 {
    let ms = now.saturating_duration_since(start).as_secs_f32() * 1000.0;
    (ms / dur_ms.max(1.0)).clamp(0.0, 1.0)
}

/// ease-out cubic：起步快、收尾缓（统一走 core eases）。
pub(crate) fn ease_out(t: f32) -> f32 {
    meowody_core::out_cubic(t)
}

/// 一帧动效计算所需的会话字段（两个菜单的 `Session` 各取各的字段填进来）。
#[derive(Clone, Copy, Debug)]
pub(crate) struct AnimFrame {
    pub(crate) instant: bool,
    pub(crate) reduced: bool,
    pub(crate) closing: Option<Closing>,
    pub(crate) opened_done: bool,
    pub(crate) open_at: Instant,
    pub(crate) now: Instant,
}

/// 当前帧的整体不透明度（0..=1）。
pub(crate) fn current_alpha(a: AnimFrame) -> f32 {
    if a.instant {
        return 1.0;
    }
    if let Some(c) = a.closing {
        let p = progress_between(c.started, a.now, if a.reduced { REDUCED_CLOSE_MS } else { CLOSE_MS });
        let eased = if a.reduced { p } else { ease_out(p) };
        let from = if c.from_alpha.is_finite() {
            c.from_alpha.clamp(0.0, 1.0)
        } else {
            0.0
        };
        return (from * (1.0 - eased)).clamp(0.0, 1.0);
    }
    if a.opened_done {
        return 1.0;
    }
    if a.reduced {
        return progress_between(a.open_at, a.now, REDUCED_OPEN_MS);
    }
    ease_out(progress_between(a.open_at, a.now, OPEN_MS))
}

/// 当前帧的整体位移（物理像素；向下为正）。`rise` 为入场起点：右键 +OPEN_RISE，托盘 -OPEN_RISE。
/// 关闭从采样 offset 单调收敛到 0。
pub(crate) fn current_offset_px(a: AnimFrame, scale: f32, rise: f32) -> i32 {
    if a.instant || a.reduced {
        return 0;
    }
    if let Some(c) = a.closing {
        let p = progress_between(c.started, a.now, CLOSE_MS).clamp(0.0, 1.0);
        return (c.from_offset_px as f32 * (1.0 - ease_out(p))).round() as i32;
    }
    if a.opened_done {
        return 0;
    }
    let dy_logical = rise * (1.0 - ease_out(progress_between(a.open_at, a.now, OPEN_MS)));
    (dy_logical * scale).round() as i32
}

/// 首帧位移：Reduced 档无位移；Full 档从 `rise` 处入场。
pub(crate) fn initial_offset_px(reduced: bool, scale: f32, rise: f32) -> i32 {
    if reduced { 0 } else { (rise * scale).round() as i32 }
}

/// 对整帧做整体透明度缩放（预乘 BGRA：四个通道一起乘）。
pub(crate) fn scale_alpha(px: &mut [u32], alpha: f32) {
    let a = alpha.clamp(0.0, 1.0);
    if a >= 1.0 {
        return;
    }
    let fa = (a * 256.0).round() as u32;
    for p in px.iter_mut() {
        let v = *p;
        let da = (v >> 24) & 0xff;
        let dr = (v >> 16) & 0xff;
        let dg = (v >> 8) & 0xff;
        let db = v & 0xff;
        // 预乘像素：四个通道同乘，再右移 8 位（+128 四舍五入）。
        let na = (da * fa + 128) >> 8;
        let nr = ((dr * fa + 128) >> 8).min(na);
        let ng = ((dg * fa + 128) >> 8).min(na);
        let nb = ((db * fa + 128) >> 8).min(na);
        *p = (na << 24) | (nr << 16) | (ng << 8) | nb;
    }
}

// ===========================================================================
// 每个菜单一份的全局运行时（窗口类 / 会话 / 输入队列 / 钩子 / 计时标志）
// ===========================================================================

/// 菜单模块的全局状态槽；两个菜单各声明一个 `static RUNTIME: MenuRuntime<Session>`，
/// 因而窗口类、会话、输入队列与钩子仍然互不共享。
pub(crate) struct MenuRuntime<S> {
    pub(crate) session: Mutex<Option<S>>,
    pub(crate) input_queue: Mutex<VecDeque<InputEvent>>,
    pub(crate) hook_hwnd: AtomicPtr<c_void>,
    pub(crate) hook_active: AtomicBool,
    pub(crate) class_registered: AtomicBool,
    pub(crate) tick_pending: AtomicBool,
}

impl<S> MenuRuntime<S> {
    pub(crate) const fn new() -> Self {
        Self {
            session: Mutex::new(None),
            input_queue: Mutex::new(VecDeque::new()),
            hook_hwnd: AtomicPtr::new(null_mut()),
            hook_active: AtomicBool::new(false),
            class_registered: AtomicBool::new(false),
            tick_pending: AtomicBool::new(false),
        }
    }

    pub(crate) fn drain_queue(&self) -> Vec<InputEvent> {
        match self.input_queue.lock() {
            Ok(mut q) => q.drain(..).collect(),
            Err(_) => Vec::new(),
        }
    }

    pub(crate) fn push_event(&self, event: InputEvent) {
        if let Ok(mut q) = self.input_queue.lock() {
            q.push_back(event);
        }
    }

    pub(crate) fn clear_queue(&self) {
        if let Ok(mut q) = self.input_queue.lock() {
            q.clear();
        }
    }

    /// 钩子回调里通知菜单窗口：有新输入待处理。
    pub(crate) fn post_input(&self, hwnd: *mut c_void) {
        let _ = unsafe { PostMessageW(Some(HWND(hwnd)), WM_APP_INPUT, WPARAM(0), LPARAM(0)) };
    }

    /// 已有会话占着菜单槽（或锁中毒）→ 不能打开新菜单。
    pub(crate) fn is_busy(&self) -> bool {
        self.session.lock().map(|g| g.is_some()).unwrap_or(true)
    }
}

/// 每个菜单的 `Session` 提供给共享脚手架的少量访问器。
pub(crate) trait MenuSessionState: Sized + Send + 'static {
    fn runtime() -> &'static MenuRuntime<Self>;
    fn hwnd(&self) -> HWND;
    /// `done` 或 `closing` 已置位（关闭进行中 / 已结束）。
    fn is_finished(&self) -> bool;
    fn mark_deactivate(&mut self);
}

// ===========================================================================
// 环境探测
// ===========================================================================

pub(crate) fn injected_failure(point: &str) -> bool {
    std::env::var("MEOWODY_GLASS_FAIL")
        .ok()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case(point))
}

pub(crate) fn transparency_enabled() -> bool {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD, REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };
    unsafe {
        let mut key = HKEY(null_mut());
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Advanced"),
            Some(0),
            KEY_READ,
            &mut key,
        )
        .is_err()
        {
            return true;
        }
        let mut kind = REG_VALUE_TYPE::default();
        let mut data: u32 = 0;
        let mut size = size_of::<u32>() as u32;
        let res = RegQueryValueExW(
            key,
            w!("EnableTransparency"),
            None,
            Some(&mut kind),
            Some(&mut data as *mut u32 as *mut u8),
            Some(&mut size),
        );
        let _ = RegCloseKey(key);
        if res.is_err() || kind != REG_DWORD {
            return true;
        }
        data != 0
    }
}

pub(crate) fn env_flag(name: &str) -> bool {
    match std::env::var(name) {
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            !(v.is_empty() || v == "0" || v == "false" || v == "off" || v == "no")
        }
        Err(_) => false,
    }
}

/// v2.4：解析配置文件里顶层的 `settings_backdrop = "..."`（忽略注释与表内同名键）。
pub(crate) fn parse_backdrop_config(text: &str) -> Option<SettingsBackdrop> {
    let mut in_table = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_table = true;
            continue;
        }
        if in_table {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "settings_backdrop" {
            continue;
        }
        let value = value.trim().trim_matches('"').trim_matches('\'');
        return SettingsBackdrop::parse(value);
    }
    None
}

/// v2.4：直接读 `%LOCALAPPDATA%\Meowody\config.toml` 里的背景档位（菜单演示 / 未覆写宿主时使用）。
pub(crate) fn read_settings_backdrop_from_disk() -> Option<SettingsBackdrop> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    let path = std::path::PathBuf::from(base).join("Meowody").join("config.toml");
    let text = std::fs::read_to_string(path).ok()?;
    parse_backdrop_config(&text)
}

/// v2.4：菜单请求的背景档位。优先环境变量（`MEOWODY_GLASS_BACKDROP` / `MEOWODY_TRAY_BACKDROP`，
/// 取值 `glass|frosted|opaque`），否则读配置文件，最后回退默认「磨砂」。
pub(crate) fn default_menu_backdrop_mode(env_var: &str) -> SettingsBackdrop {
    if let Ok(raw) = std::env::var(env_var)
        && let Some(mode) = SettingsBackdrop::parse(&raw)
    {
        return mode;
    }
    read_settings_backdrop_from_disk().unwrap_or(SettingsBackdrop::Frosted)
}

/// v2.4：系统级条件 + 用户档位 → 实际效果与降级原因。
///
/// 顺序：系统透明效果关 → 高对比度 → 强制实底（因透明不可用）→ 用户档位。
/// 用户主动选择「不透明」不是降级（`fallback_reason` 为 `None`）。
pub(crate) fn decide_effect(
    force_solid: bool,
    transparent_ok: bool,
    high_contrast: bool,
    requested: SettingsBackdrop,
) -> (Effect, Option<&'static str>) {
    if !transparent_ok {
        return (Effect::Solid, Some("transparency-off"));
    }
    if high_contrast {
        return (Effect::Solid, Some("high-contrast"));
    }
    if force_solid {
        return (Effect::Solid, Some("blur-unavailable"));
    }
    match requested {
        SettingsBackdrop::Glass => (Effect::Glass, None),
        SettingsBackdrop::Frosted => (Effect::Frosted, None),
        SettingsBackdrop::Opaque => (Effect::Solid, None),
    }
}

/// 系统透明效果关 / 高对比度 / 强制实底 → 实底；否则按用户档位。
pub(crate) fn resolve_effect(force_solid: bool, requested: SettingsBackdrop) -> (Effect, Option<&'static str>) {
    decide_effect(
        force_solid,
        transparency_enabled(),
        crate::system::is_high_contrast(),
        requested,
    )
}

// ===========================================================================
// v2.4：兄弟底板窗（菜单窗正后方，承载路线 A / B 的实时底图）
// ===========================================================================

/// 底板窗挂载的路线：A = Windows.UI.Composition；B = SetWindowCompositionAttribute Accent。
#[allow(dead_code)]
enum BackdropRoute {
    Composition(CompositionBackdrop),
    Accent,
}

/// 菜单窗正后方的兄弟底板窗：`WS_POPUP` + `TOOLWINDOW | NOACTIVATE | TRANSPARENT | TOPMOST`。
///
/// 菜单窗本身是 `WS_EX_LAYERED` 分层窗（逐像素 alpha 画投影 / 圆角 / 淡入淡出），既挂不了
/// 合成底板，也吃不到 Accent 模糊。因此真实底图放在紧贴其下的兄弟窗上，菜单只画薄染色层
/// 与内容。`Drop` 时先释放合成底板再销毁窗口；收尾时先 drop 本结构再销毁菜单窗。
pub(crate) struct MenuBackdrop {
    hwnd: HWND,
    route: Option<BackdropRoute>,
    x: i32,
    y: i32,
}

impl MenuBackdrop {
    /// 以不抢焦点的方式显示并置顶（必须在菜单窗 `show_no_activate` 之前调用）。
    pub(crate) fn show(&self) {
        show_no_activate(self.hwnd);
    }

    /// 关闭淡出接近结束时隐藏，避免磨砂底板在菜单内容完全消失后仍多留一帧。
    pub(crate) fn hide(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }

    /// 每帧呈现时同步底板窗位置（入场 / 关闭位移与菜单窗同一偏移）；尺寸 / 圆角 / z 序不变。
    pub(crate) fn follow(&mut self, x: i32, y: i32) {
        if x == self.x && y == self.y {
            return;
        }
        unsafe {
            let _ = SetWindowPos(self.hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
        self.x = x;
        self.y = y;
    }
}

impl Drop for MenuBackdrop {
    fn drop(&mut self) {
        // 先释放合成底板（COM 引用），再销毁窗口。
        self.route.take();
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                let _ = DestroyWindow(self.hwnd);
            }
            self.hwnd = HWND(null_mut());
        }
    }
}

/// 面板（= 底板窗）在屏幕上的物理像素矩形：菜单窗原点 + 面板留白偏移 + 当前动效位移。
pub(crate) fn panel_screen_rect(win_x: i32, win_y: i32, layout: &Layout, dy_px: i32) -> (i32, i32, i32, i32) {
    (
        win_x + layout.off_x,
        win_y + layout.off_y + dy_px,
        layout.menu_w,
        layout.menu_h,
    )
}

/// 底板窗圆角半径（物理像素；16 逻辑像素 × scale）。
pub(crate) fn panel_corner_radius_px(layout: &Layout) -> i32 {
    (MENU_RADIUS_LOGICAL * layout.scale).round().max(1.0) as i32
}

/// 给底板窗裁出与面板一致的圆角（`SetWindowRgn` 成功后区域归系统所有，不可再删除）。
fn apply_panel_region(hwnd: HWND, layout: &Layout) -> bool {
    let radius = panel_corner_radius_px(layout);
    let rgn = unsafe { CreateRoundRectRgn(0, 0, layout.menu_w + 1, layout.menu_h + 1, radius * 2, radius * 2) };
    if rgn.0.is_null() {
        return false;
    }
    unsafe { SetWindowRgn(hwnd, Some(rgn), true) != 0 }
}

unsafe extern "system" fn backdrop_def_window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn create_backdrop_window(
    noredirection: bool,
    x: i32,
    y: i32,
    layout: &Layout,
    log_prefix: &str,
) -> Result<HWND, &'static str> {
    let hinstance: HINSTANCE = match unsafe { GetModuleHandleW(None) } {
        Ok(h) => h.into(),
        Err(_) => return Err("backdrop-window"),
    };
    if !BACKDROP_CLASS_REGISTERED.swap(true, Ordering::SeqCst) {
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: WNDCLASS_STYLES(CS_HREDRAW.0 | CS_VREDRAW.0),
            lpfnWndProc: Some(backdrop_def_window_proc),
            hInstance: hinstance,
            hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH(null_mut()),
            lpszClassName: BACKDROP_CLASS_NAME,
            ..Default::default()
        };
        if unsafe { RegisterClassExW(&wc) } == 0 {
            BACKDROP_CLASS_REGISTERED.store(false, Ordering::SeqCst);
            info!("{log_prefix} error=backdrop_register_class");
            return Err("backdrop-window");
        }
    }
    let mut flags = WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0 | WS_EX_TRANSPARENT.0 | WS_EX_TOPMOST.0;
    if noredirection {
        flags |= WS_EX_NOREDIRECTIONBITMAP.0;
    }
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(flags),
            BACKDROP_CLASS_NAME,
            w!(""),
            WS_POPUP,
            x,
            y,
            layout.menu_w,
            layout.menu_h,
            None,
            None,
            Some(hinstance),
            None,
        )
    };
    match hwnd {
        Ok(h) => Ok(h),
        Err(e) => {
            info!("{log_prefix} error=backdrop_window {e}");
            Err("backdrop-window")
        }
    }
}

/// v2.4：创建菜单兄弟底板窗并挂载路线 A → 路线 B；两者都失败返回 `Err("backdrop-window")`。
///
/// 路线 A 窗口必须带 `WS_EX_NOREDIRECTIONBITMAP`（且必须在 `CreateWindowExW` 时给出），
/// `CompositionBackdrop::attach` 失败时销毁该窗、以不带此样式的窗口重试路线 B
/// （`DwmExtendFrameIntoClientArea` + `apply_accent`）。演示环境变量：
/// `{env_prefix}_FORCE_ACCENT=1` 跳过路线 A；`{env_prefix}_BACKDROP_FAIL=1` 或
/// `MEOWODY_MENU_BACKDROP_FAIL=1` 模拟两条路线都失败（调用方记 `fallback reason=backdrop-window`）。
pub(crate) fn create_menu_backdrop(
    x: i32,
    y: i32,
    layout: &Layout,
    mode: SettingsBackdrop,
    theme_dark: bool,
    log_prefix: &str,
    env_prefix: &str,
) -> Result<MenuBackdrop, &'static str> {
    if env_flag(&format!("{env_prefix}_BACKDROP_FAIL")) || env_flag("MEOWODY_MENU_BACKDROP_FAIL") {
        info!("{log_prefix} backdrop_injected_failure=true");
        return Err("backdrop-window");
    }
    let force_accent = env_flag(&format!("{env_prefix}_FORCE_ACCENT"));
    if !force_accent {
        // 路线 A：Windows.UI.Composition。
        if let Ok(hwnd) = create_backdrop_window(true, x, y, layout, log_prefix) {
            if apply_panel_region(hwnd, layout) {
                match CompositionBackdrop::attach(hwnd, mode, theme_dark) {
                    Ok(composition) => {
                        return Ok(MenuBackdrop {
                            hwnd,
                            route: Some(BackdropRoute::Composition(composition)),
                            x,
                            y,
                        });
                    }
                    Err(error) => {
                        info!("{log_prefix} backdrop_route=composition_failed error={error}");
                    }
                }
            } else {
                info!("{log_prefix} backdrop_route=composition_failed error=set_window_rgn");
            }
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    } else {
        info!("{log_prefix} backdrop_route=composition_skipped reason=force_accent");
    }
    if mode == SettingsBackdrop::Glass && crate::web_settings::os_build_number().is_some_and(|build| build >= 22000) {
        info!("{log_prefix} backdrop_route=accent_skipped reason=glass_opaque_on_win11");
        return Err("backdrop-window");
    }
    // 路线 B：SetWindowCompositionAttribute Accent（窗口不能带 WS_EX_NOREDIRECTIONBITMAP）。
    if let Ok(hwnd) = create_backdrop_window(false, x, y, layout, log_prefix) {
        if apply_panel_region(hwnd, layout) {
            if apply_accent(hwnd, mode, theme_dark) {
                return Ok(MenuBackdrop {
                    hwnd,
                    route: Some(BackdropRoute::Accent),
                    x,
                    y,
                });
            }
            info!("{log_prefix} backdrop_route=accent_failed reason=set_window_composition_attribute");
        } else {
            info!("{log_prefix} backdrop_route=accent_failed error=set_window_rgn");
        }
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
    Err("backdrop-window")
}

/// 菜单锚点所在显示器的工作区与 DPI（失败时回退 1920×1080 / 96 DPI）。
pub(crate) fn monitor_work_area_and_dpi(anchor: POINT) -> (RECT, u32) {
    let hmon = unsafe { MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST) };
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(hmon, &mut mi).as_bool() } {
        mi.rcWork = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
    }
    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    let dpi = match unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) } {
        Ok(()) if dpi_x >= 48 => dpi_x,
        _ => 96,
    };
    (mi.rcWork, dpi)
}

// ===========================================================================
// 输入钩子 / 窗口过程
// ===========================================================================

pub(crate) fn is_menu_key(vk: u32) -> bool {
    matches!(
        vk,
        KEY_ESCAPE | KEY_TAB | KEY_RETURN | KEY_SPACE | KEY_LEFT | KEY_UP | KEY_RIGHT | KEY_DOWN | KEY_HOME | KEY_END
    )
}

pub(crate) unsafe fn key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { (GetAsyncKeyState(vk.0 as i32) as u16 & 0x8000) != 0 }
}

pub(crate) unsafe extern "system" fn mouse_hook_proc<S: MenuSessionState>(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let rt = S::runtime();
        if code >= 0 && rt.hook_active.load(Ordering::SeqCst) {
            let hwnd = rt.hook_hwnd.load(Ordering::SeqCst);
            if !hwnd.is_null() {
                let msg = wparam.0 as u32;
                let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
                let kind = match msg {
                    WM_MOUSEMOVE => Some(InputKind::Move),
                    WM_LBUTTONDOWN => Some(InputKind::LDown),
                    WM_LBUTTONUP => Some(InputKind::LUp),
                    WM_RBUTTONDOWN => Some(InputKind::RDown),
                    WM_RBUTTONUP => Some(InputKind::RUp),
                    WM_MBUTTONDOWN => Some(InputKind::MDown),
                    WM_MBUTTONUP => Some(InputKind::MUp),
                    WM_XBUTTONDOWN => Some(InputKind::XDown),
                    WM_XBUTTONUP => Some(InputKind::XUp),
                    _ => None,
                };
                if let Some(kind) = kind {
                    rt.push_event(InputEvent {
                        kind,
                        x: info.pt.x,
                        y: info.pt.y,
                    });
                    rt.post_input(hwnd);
                    // 移动事件放行（不改语义）；其余已识别的按键 / 点击消息在菜单打开期间吞掉，
                    // 避免漏给前台窗口（滚轮不在识别列表内，照常放行）。
                    if msg != WM_MOUSEMOVE {
                        return LRESULT(1);
                    }
                }
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}

pub(crate) unsafe extern "system" fn keyboard_hook_proc<S: MenuSessionState>(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let rt = S::runtime();
        if code >= 0 && rt.hook_active.load(Ordering::SeqCst) {
            let hwnd = rt.hook_hwnd.load(Ordering::SeqCst);
            if !hwnd.is_null() {
                let msg = wparam.0 as u32;
                if matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP) {
                    let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
                    let vk = info.vkCode;
                    if is_menu_key(vk) {
                        // Alt 组合（Alt+Tab / Alt+Space / Ctrl+Alt+...）放行给系统/全局热键单次执行。
                        let alt = (info.flags.0 & 0x20) != 0;
                        if !alt {
                            if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
                                let kind = if vk == KEY_TAB && key_down(VK_SHIFT) {
                                    InputKind::KeyBackTab
                                } else {
                                    InputKind::Key(vk)
                                };
                                rt.push_event(InputEvent { kind, x: 0, y: 0 });
                                rt.post_input(hwnd);
                            } else {
                                rt.push_event(InputEvent {
                                    kind: InputKind::KeyUp(vk),
                                    x: 0,
                                    y: 0,
                                });
                                rt.post_input(hwnd);
                            }
                            return LRESULT(1);
                        }
                    }
                }
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}

pub(crate) unsafe extern "system" fn menu_wndproc<S: MenuSessionState>(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_APP_INPUT => {
                // 队列已由钩子写好；`show()` 的消息循环在 Dispatch 之后统一 drain。
                LRESULT(0)
            }
            WM_TIMER => {
                S::runtime().tick_pending.store(true, Ordering::SeqCst);
                LRESULT(0)
            }
            WM_DESTROY => {
                if let Ok(mut g) = S::runtime().session.lock()
                    && let Some(s) = g.as_mut()
                    && s.hwnd() == hwnd
                    && !s.is_finished()
                {
                    s.mark_deactivate();
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// 安装全局低级鼠标 / 键盘钩子；任一个失败则两个都卸载并返回 `using_hook = false`。
pub(crate) fn install_input_hooks<S: MenuSessionState>(
    hinstance: HINSTANCE,
    hwnd: HWND,
) -> (Option<HHOOK>, Option<HHOOK>, bool) {
    let rt = S::runtime();
    rt.hook_hwnd.store(hwnd.0, Ordering::SeqCst);
    let mut mouse_hook = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc::<S>), Some(hinstance), 0).ok() };
    let mut keyboard_hook =
        unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc::<S>), Some(hinstance), 0).ok() };
    let using_hook = mouse_hook.is_some() && keyboard_hook.is_some();
    if !using_hook {
        unsafe {
            if let Some(h) = mouse_hook.take() {
                let _ = UnhookWindowsHookEx(h);
            }
            if let Some(h) = keyboard_hook.take() {
                let _ = UnhookWindowsHookEx(h);
            }
        }
    }
    rt.hook_active.store(using_hook, Ordering::SeqCst);
    (mouse_hook, keyboard_hook, using_hook)
}

/// 关闭期释放全局输入钩子（不再抢输入；计时器保留驱动尾帧）。
pub(crate) fn release_hooks<S: MenuSessionState>(
    mouse_hook: &mut Option<HHOOK>,
    keyboard_hook: &mut Option<HHOOK>,
    using_hook: &mut bool,
) {
    let rt = S::runtime();
    rt.hook_active.store(false, Ordering::SeqCst);
    rt.hook_hwnd.store(null_mut(), Ordering::SeqCst);
    unsafe {
        if let Some(h) = mouse_hook.take() {
            let _ = UnhookWindowsHookEx(h);
        }
        if let Some(h) = keyboard_hook.take() {
            let _ = UnhookWindowsHookEx(h);
        }
    }
    *using_hook = false;
}

/// 启动自适应周期计时器；失败时按原清理路径摘钩子、销毁窗口并清空输入队列。
pub(crate) fn start_timer_or_cleanup<S: MenuSessionState>(
    hwnd: HWND,
    timer_ms: u32,
    timer_id: usize,
    mouse_hook: &mut Option<HHOOK>,
    keyboard_hook: &mut Option<HHOOK>,
    log_prefix: &str,
    backdrop: &mut Option<MenuBackdrop>,
) -> Result<usize, &'static str> {
    let rt = S::runtime();
    let timer = if injected_failure("timer") {
        0
    } else {
        unsafe { SetTimer(Some(hwnd), timer_id, timer_ms, None) }
    };
    if timer == 0 {
        info!("{log_prefix} error=timer injected={}", injected_failure("timer"));
        rt.hook_active.store(false, Ordering::SeqCst);
        rt.hook_hwnd.store(null_mut(), Ordering::SeqCst);
        drop(backdrop.take());
        unsafe {
            if let Some(h) = mouse_hook.take() {
                let _ = UnhookWindowsHookEx(h);
            }
            if let Some(h) = keyboard_hook.take() {
                let _ = UnhookWindowsHookEx(h);
            }
            let _ = DestroyWindow(hwnd);
        }
        rt.clear_queue();
        rt.tick_pending.store(false, Ordering::SeqCst);
        return Err("timer");
    }
    begin_high_res_timers();
    Ok(timer)
}

/// 会话槽安装失败（锁中毒）时的清理：摘钩子、停计时器、销毁窗口（不触碰宿主 / 队列标志）。
pub(crate) fn cleanup_failed_install<S: MenuSessionState>(
    hwnd: HWND,
    mouse_hook: Option<HHOOK>,
    keyboard_hook: Option<HHOOK>,
    timer: usize,
    timer_id: usize,
    backdrop: Option<MenuBackdrop>,
) {
    let rt = S::runtime();
    rt.hook_active.store(false, Ordering::SeqCst);
    rt.hook_hwnd.store(null_mut(), Ordering::SeqCst);
    drop(backdrop);
    unsafe {
        if let Some(h) = mouse_hook {
            let _ = UnhookWindowsHookEx(h);
        }
        if let Some(h) = keyboard_hook {
            let _ = UnhookWindowsHookEx(h);
        }
        if timer != 0 {
            let _ = KillTimer(Some(hwnd), timer_id);
            end_high_res_timers();
        }
        let _ = DestroyWindow(hwnd);
    }
}

/// 收尾：摘钩子 / 停计时器 / 隐藏并销毁窗口 / 清空输入队列与计时标志。
pub(crate) fn teardown_window<S: MenuSessionState>(
    hwnd: HWND,
    mouse_hook: Option<HHOOK>,
    keyboard_hook: Option<HHOOK>,
    timer: usize,
    timer_id: usize,
    backdrop: Option<MenuBackdrop>,
) {
    let rt = S::runtime();
    rt.hook_active.store(false, Ordering::SeqCst);
    rt.hook_hwnd.store(null_mut(), Ordering::SeqCst);
    // v2.4：先销毁底板窗，再销毁菜单窗。
    drop(backdrop);
    unsafe {
        if let Some(h) = mouse_hook {
            let _ = UnhookWindowsHookEx(h);
        }
        if let Some(h) = keyboard_hook {
            let _ = UnhookWindowsHookEx(h);
        }
        if timer != 0 {
            let _ = KillTimer(Some(hwnd), timer_id);
        }
        let _ = ShowWindow(hwnd, SW_HIDE);
        let _ = DestroyWindow(hwnd);
    }
    rt.clear_queue();
    rt.tick_pending.store(false, Ordering::SeqCst);
}

// ===========================================================================
// 窗口创建 / 首帧呈现
// ===========================================================================

pub(crate) type WndProc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

/// 注册窗口类（进程内只注册一次）并创建分层弹出窗口。
pub(crate) fn create_menu_window<S: MenuSessionState>(
    class_name: PCWSTR,
    wndproc: WndProc,
    owner: HWND,
    win_x: i32,
    win_y: i32,
    layout: &Layout,
    log_prefix: &str,
) -> Result<(HWND, HINSTANCE), &'static str> {
    let rt = S::runtime();
    let hinstance: HINSTANCE = match unsafe { GetModuleHandleW(None) } {
        Ok(h) => h.into(),
        Err(_) => return Err("create_window"),
    };
    if !rt.class_registered.swap(true, Ordering::SeqCst) {
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: WNDCLASS_STYLES(CS_HREDRAW.0 | CS_VREDRAW.0),
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
            lpszClassName: class_name,
            ..Default::default()
        };
        let atom = unsafe { RegisterClassExW(&wc) };
        if atom == 0 {
            rt.class_registered.store(false, Ordering::SeqCst);
            info!("{log_prefix} error=register_class");
            return Err("create_window");
        }
    }

    let owner_opt = if owner.0.is_null() { None } else { Some(owner) };
    let ex = WINDOW_EX_STYLE(WS_EX_LAYERED.0 | WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0 | WS_EX_TOPMOST.0);
    let hwnd = unsafe {
        CreateWindowExW(
            ex,
            class_name,
            w!(""),
            WS_POPUP,
            win_x,
            win_y,
            layout.win_w,
            layout.win_h,
            owner_opt,
            None,
            Some(hinstance),
            None,
        )
    };
    match hwnd {
        Ok(h) => Ok((h, hinstance)),
        Err(e) => {
            info!("{log_prefix} error=create_window {e}");
            Err("create_window")
        }
    }
}

/// 对帧副本做首帧 alpha 缩放并呈现（`dy0` 为入场位移）。
pub(crate) fn present_first_frame(
    hwnd: HWND,
    win_x: i32,
    win_y: i32,
    layout: &Layout,
    frame: &mut [u32],
    initial_alpha: f32,
    dy0: i32,
) -> bool {
    scale_alpha(frame, initial_alpha);
    paint::present_layered(hwnd, Some((win_x, win_y + dy0)), layout.win_w, layout.win_h, frame)
}

/// 首个呈现在 `(win_x, win_y + dy0)` 的帧上成功；随后以不抢焦点的方式显示并置顶。
pub(crate) fn show_no_activate(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::glass_menu::{Layout, MENU_H, MENU_W};

    #[test]
    fn v24_parse_backdrop_config_reads_only_top_level_key() {
        let text = "\
# Meowody config
theme = \"dark\"
settings_backdrop = \"glass\"
[media_bar]
settings_backdrop = \"opaque\"
";
        assert_eq!(parse_backdrop_config(text), Some(SettingsBackdrop::Glass));
        assert_eq!(
            parse_backdrop_config("settings_backdrop = 'frosted'\n"),
            Some(SettingsBackdrop::Frosted)
        );
        assert_eq!(
            parse_backdrop_config("settings_backdrop = \"opaque\"\n"),
            Some(SettingsBackdrop::Opaque)
        );
        assert_eq!(parse_backdrop_config("[table]\nsettings_backdrop = \"glass\"\n"), None);
        assert_eq!(parse_backdrop_config("settings_backdrop = \"bogus\"\n"), None);
        assert_eq!(parse_backdrop_config(""), None);
    }

    #[test]
    fn v24_decide_effect_priority_and_requested_modes() {
        use SettingsBackdrop::{Frosted, Glass, Opaque};
        assert_eq!(
            decide_effect(false, false, false, Glass),
            (Effect::Solid, Some("transparency-off"))
        );
        assert_eq!(
            decide_effect(false, true, true, Frosted),
            (Effect::Solid, Some("high-contrast"))
        );
        assert_eq!(
            decide_effect(true, true, false, Glass),
            (Effect::Solid, Some("blur-unavailable"))
        );
        assert_eq!(
            decide_effect(true, true, true, Opaque),
            (Effect::Solid, Some("high-contrast"))
        );
        assert_eq!(decide_effect(false, true, false, Glass), (Effect::Glass, None));
        assert_eq!(decide_effect(false, true, false, Frosted), (Effect::Frosted, None));
        assert_eq!(decide_effect(false, true, false, Opaque), (Effect::Solid, None));
    }

    #[test]
    fn v24_panel_geometry_tracks_layout_dpi() {
        let layout = Layout::compute(144);
        assert_eq!(layout.menu_w, (MENU_W * 1.5).round() as i32);
        assert_eq!(layout.menu_h, (MENU_H * 1.5).round() as i32);
        let (x, y, w, h) = panel_screen_rect(100, 200, &layout, -6);
        assert_eq!(
            (x, y, w, h),
            (100 + layout.off_x, 200 + layout.off_y - 6, layout.menu_w, layout.menu_h)
        );
        assert_eq!(panel_corner_radius_px(&layout), 24);
        let tray = Layout::compute_tray(120);
        assert_eq!(panel_corner_radius_px(&tray), 20);
        let (tx, ty, tw, th) = panel_screen_rect(10, 20, &tray, 4);
        assert_eq!(
            (tx, ty, tw, th),
            (10 + tray.off_x, 20 + tray.off_y + 4, tray.menu_w, tray.menu_h)
        );
    }

    #[test]
    fn v24_default_menu_backdrop_mode_prefers_env_override() {
        let key = "MEOWODY_MENU_UNIT_BACKDROP_ENV";
        unsafe {
            std::env::set_var(key, "opaque");
        }
        assert_eq!(default_menu_backdrop_mode(key), SettingsBackdrop::Opaque);
        unsafe {
            std::env::set_var(key, "glass");
        }
        assert_eq!(default_menu_backdrop_mode(key), SettingsBackdrop::Glass);
        unsafe {
            std::env::remove_var(key);
        }
    }

    #[test]
    fn v24_create_menu_backdrop_honors_injected_failure() {
        let key = "MEOWODY_MENU_UNIT_BACKDROP_FAIL";
        unsafe {
            std::env::set_var(key, "1");
        }
        let layout = Layout::compute(144);
        let result = create_menu_backdrop(
            0,
            0,
            &layout,
            SettingsBackdrop::Frosted,
            true,
            "unit_menu",
            "MEOWODY_MENU_UNIT",
        );
        unsafe {
            std::env::remove_var(key);
        }
        assert_eq!(result.err(), Some("backdrop-window"));
    }
}
