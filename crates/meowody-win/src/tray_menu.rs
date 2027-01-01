// SPDX-License-Identifier: GPL-3.0-only
//! 批次 11：托盘玻璃菜单（「显示媒体条」勾选 + 原 6 入口 + 版本/状态头）。
//!
//! 视觉与 `glass_menu`（媒体条右键菜单）同一套配方：296×304 逻辑像素、16px 圆角、
//! 兄弟底板窗（v2.4：路线 A 合成底板 → B Accent → 实色；不可用 / 高对比 / 关闭透明效果时
//! 自动实底；菜单只画薄染色层与内容）、悬停 / 按下 / 焦点环 / 危险色、220ms 打开与 100ms
//! 关闭（减少动效时 100/80ms 纯 alpha；Instant 即时显隐）。
//!
//! 与右键菜单的关系：
//! * 窗口类、`SESSION`、输入队列、钩子与计时器全部独立，不共享全局状态；
//! * 复用 `glass_menu` 的 `Layout` 基础、`paint` 图元/背板/呈现与 `icons` 光栅器；
//! * 选中动作在确认瞬间经 [`TrayMenuHost::tray_menu_action`] 立即投递（不等关闭淡出；
//!   菜单内没有内联动作：←/→ 不切歌、Space 只激活当前聚焦行），[`show_tray`] 的返回值
//!   只描述结果（选中的动作 / 取消 / 失败），宿主**不得**再次执行动作；
//! * 勾选态实时性：打开期间每 50 ms 调一次 [`TrayMenuHost::tray_menu_model`]，媒体条可见性
//!   或状态变化会直接反映到勾选框与头部「媒体条显示中 / 媒体条已隐藏」文案；
//! * 不抢焦点：`WS_EX_NOACTIVATE` + `SW_SHOWNOACTIVATE` + `MA_NOACTIVATE`，前台窗口
//!   发生变化（Alt+Tab、点了别的窗口）自动关闭。

use std::mem::size_of;
#[cfg(test)]
use std::ptr::null_mut;
use std::sync::atomic::Ordering;
use std::time::Instant;

use tracing::info;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
    VIRTUAL_KEY, VK_ESCAPE, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, DispatchMessageW, GetClassNameW, GetCursorPos, GetForegroundWindow, GetMessageW, HHOOK,
    IsWindowVisible, MSG, PM_REMOVE, PeekMessageW, PostQuitMessage, SetTimer, TranslateMessage, WM_QUIT,
};
use windows::core::{PCWSTR, w};

use crate::glass_menu::paint::{self, TextCache, TrayPaintState};
use crate::glass_menu::{ActiveInput, Effect, Layout, MenuArtwork, MenuOpenOutcome, Theme};
#[cfg(test)]
use crate::menu_common::ease_out;
use crate::menu_common::{
    AnimFrame, CLOSE_MS, CURSOR_GAP, CloseReason, Closing, InputEvent, InputKind, KEY_DOWN, KEY_END, KEY_ESCAPE,
    KEY_HOME, KEY_LEFT, KEY_RETURN, KEY_RIGHT, KEY_SPACE, KEY_TAB, KEY_TAB_BACK, KEY_UP, MenuBackdrop, MenuRuntime,
    MenuSessionState, OPEN_MS, OPEN_RISE, POLL_INTERVAL, REDUCED_CLOSE_MS, REDUCED_OPEN_MS, cleanup_failed_install,
    create_menu_backdrop, create_menu_window, current_alpha as common_alpha, current_offset_px as common_offset_px,
    default_menu_backdrop_mode, env_flag, initial_offset_px, injected_failure, install_input_hooks, key_down,
    menu_tick_ms, monitor_work_area_and_dpi, mouse_move_exceeds_threshold, panel_screen_rect, present_first_frame,
    press_within_hysteresis, progress_between, pt_in_rect, release_hooks, resolve_effect, scale_alpha,
    show_no_activate, start_timer_or_cleanup, teardown_window,
};
use crate::taskbar::Edge;

// ===========================================================================
// 公共 API
// ===========================================================================

/// 托盘菜单的 6 个动作（顺序即菜单顺序）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayMenuAction {
    /// 显示媒体条（勾选框切换显示/隐藏媒体条）。
    ToggleVisible,
    OpenSettings,
    OpenAbout,
    /// 诊断信息…（由会话层打开设置窗口并跳到「诊断」页）。
    DumpDiagnostics,
    OpenLogFolder,
    Quit,
}

impl TrayMenuAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::ToggleVisible => "显示媒体条",
            Self::OpenSettings => "设置…",
            Self::OpenAbout => "关于…",
            Self::DumpDiagnostics => "诊断信息…",
            Self::OpenLogFolder => "打开日志文件夹",
            Self::Quit => "退出",
        }
    }
}

pub(crate) const TRAY_ACTIONS: [TrayMenuAction; 6] = [
    TrayMenuAction::ToggleVisible,
    TrayMenuAction::OpenSettings,
    TrayMenuAction::OpenAbout,
    TrayMenuAction::DumpDiagnostics,
    TrayMenuAction::OpenLogFolder,
    TrayMenuAction::Quit,
];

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

/// 托盘菜单一帧模型（每次打开 + 打开期间每 50ms 读取）。
#[derive(Debug, Clone, PartialEq)]
pub struct TrayMenuModel {
    /// 媒体条当前是否可见（决定勾选框与头部状态文案）。
    pub visible: bool,
    /// 版本号字符串（不含 `v` 前缀，如 `"2.0.0"`）。
    pub version: String,
    /// 头部应用图标（RGBA8，直通 alpha）；`None` 时画内置三柱兜底图标。
    pub app_icon: Option<std::sync::Arc<MenuArtwork>>,
}

impl Default for TrayMenuModel {
    fn default() -> Self {
        Self {
            visible: true,
            version: crate::system::version_string(),
            app_icon: None,
        }
    }
}

/// 托盘菜单宿主回调（全部在 `show_tray` 所在线程、不持菜单锁时调用）。
pub trait TrayMenuHost {
    /// 打开时与每 50 ms 节拍读取当前模型。
    fn tray_menu_model(&mut self) -> TrayMenuModel;
    /// 打开期间每 50 ms 调一次（默认空实现）。
    fn tray_menu_tick(&mut self) {}
    /// 是否减少动效（真 → 零位移；Reduced 仍做 100/80ms 纯 alpha）。
    fn menu_reduced_motion(&mut self) -> bool {
        false
    }
    /// v2.1 Instant 档：完全不播动效。
    fn menu_instant(&mut self) -> bool {
        false
    }
    /// v2.1 U7：菜单按实时动效档位驱动开合/定时器。
    fn menu_motion_tier(&mut self) -> meowody_core::appearance::MotionTier {
        if self.menu_instant() {
            meowody_core::appearance::MotionTier::Instant
        } else if self.menu_reduced_motion() {
            meowody_core::appearance::MotionTier::Reduced
        } else {
            meowody_core::appearance::MotionTier::Full
        }
    }
    /// v2.1 U1：选中项在确认瞬间立即投递（不等 100ms 尾帧）。
    fn tray_menu_action(&mut self, _action: TrayMenuAction) {}
    /// 当前配色主题是否深色。
    fn menu_is_dark(&mut self) -> bool {
        true
    }
    /// v2.4：当前「设置 → 背景」档位（玻璃 / 磨砂 / 不透明），决定托盘菜单底板窗用哪一档。
    ///
    /// 会话层应覆写为内存里的 `settings_backdrop`；默认实现先读 `MEOWODY_TRAY_BACKDROP`
    /// （`glass|frosted|opaque`），再读配置文件，最后回退磨砂。
    fn menu_backdrop_mode(&mut self) -> meowody_core::config::SettingsBackdrop {
        default_menu_backdrop_mode("MEOWODY_TRAY_BACKDROP")
    }
    /// 每个消息节拍（~16ms）调用：宿主保活媒体条渲染，避免菜单开着时媒体条冻住。
    fn menu_pump(&mut self) {}
}

/// 弹出玻璃托盘菜单并阻塞到关闭，返回菜单关闭的结果。
///
/// **动作派发契约**：选中某项时，菜单在确认瞬间（关闭淡出开始前）就调用
/// [`TrayMenuHost::tray_menu_action`]；宿主的 `tray_menu_action` 负责真正执行动作。
/// 返回的 `MenuOpenOutcome::Chosen(action)` 只是结果记录，宿主**不能**再执行一次
/// （应用层 `show_glass_tray_menu` 仅在 `Failed` 时回退原生菜单，就是依赖这个契约）。
///
/// 返回时菜单窗口、钩子、计时器**已经全部销毁**，调用方可以安全打开设置窗、
/// 隐藏媒体条或执行退出。
///
/// `icon_rect`：托盘图标当前在屏幕上的物理像素外框（来自 `TrayIconEvent` 或 `TrayIcon::rect`）；
/// 为 `None` 时退回以当前光标位置为锚点。`taskbar_edge` 用于决定菜单朝任务栏内侧展开的方向。
pub fn show_tray(
    host: &mut dyn TrayMenuHost,
    owner: HWND,
    icon_rect: Option<RECT>,
    taskbar_edge: Option<Edge>,
) -> MenuOpenOutcome<TrayMenuAction> {
    // 在创建菜单窗口、安装键盘钩子之前：若托盘溢出面板持有前台焦点，先让 Shell 收起它，
    // 避免玻璃菜单与溢出面板重叠，也避免菜单的 fg_initial 锚定在即将消失的溢出窗口上。
    dismiss_tray_overflow_if_foreground();
    let t0 = Instant::now();
    if let Err(reason) = begin(host, owner, icon_rect, taskbar_edge, t0) {
        info!("tray_menu failed reason={reason}");
        return MenuOpenOutcome::Failed(reason);
    }
    run_message_loop(host);
    finish(host)
}

pub(crate) fn is_overflow_class_name(cls: &str) -> bool {
    matches!(cls, "TopLevelWindowForOverflowXamlIsland" | "NotifyIconOverflowWindow")
}

/// 溢出面板开着时用户右键图标：原生 `TrackPopupMenu` 会 `SetForegroundWindow` 触发溢出收起，
/// 而玻璃菜单是 `WS_EX_NOACTIVATE`（不抢焦点），Shell 的 XAML 溢出面板收不到前台变化 WinEvent。
/// 此时溢出窗口本身就是前台窗口：在菜单钩子安装前向它发一次真实 Esc（系统路由给前台溢出面板，
/// 不会落到其它应用），Shell 收起溢出并把前台交还任务栏；最多等 200ms，期间泵线程消息防卡。
fn dismiss_tray_overflow_if_foreground() {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() || !IsWindowVisible(fg).as_bool() {
            return;
        }
        let mut buf = [0u16; 128];
        let n = GetClassNameW(fg, &mut buf);
        if n <= 0 {
            return;
        }
        let cls = String::from_utf16_lossy(&buf[..n as usize]);
        if !is_overflow_class_name(&cls) {
            return;
        }
        let mk = |flags: KEYBD_EVENT_FLAGS| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_ESCAPE,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let inputs = [mk(KEYBD_EVENT_FLAGS(0)), mk(KEYEVENTF_KEYUP)];
        let sent = SendInput(&inputs, size_of::<INPUT>() as i32);
        if sent != 2 {
            info!("tray_menu dismiss_overflow send_input sent={sent}");
            return;
        }
        let t0 = Instant::now();
        let mut msg = MSG::default();
        while t0.elapsed() < std::time::Duration::from_millis(200) {
            if !IsWindowVisible(fg).as_bool() {
                break;
            }
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                // M-10：排空循环收到 `WM_QUIT` 要重投（不派发）——否则关闭过渡
                // 期间到达的退出请求会被 `DispatchMessageW` 吞掉。
                if msg.message == WM_QUIT {
                    PostQuitMessage(msg.wParam.0 as i32);
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        info!(
            "tray_menu dismiss_overflow class={} closed={} wait_ms={:.1}",
            cls,
            !IsWindowVisible(fg).as_bool(),
            t0.elapsed().as_secs_f64() * 1000.0
        );
    }
}

// ===========================================================================
// 几何 / 命中 / 焦点（纯函数）
// ===========================================================================

const WORK_MARGIN: f32 = 8.0;

const CLASS_NAME: PCWSTR = w!("Meowody.GlassTrayMenu");
const TIMER_ID: usize = 0x0054_524D;

fn clamp_span(v: i32, lo: i32, hi: i32) -> i32 {
    let hi = hi.max(lo);
    v.clamp(lo, hi)
}

/// 锚定托盘图标（或光标兜底）并夹进所在显示器工作区，保证完整可见且不压任务栏。
// 8 个参数都是定位所需的正交几何量，整体语义由下面的单测逐项覆盖；不拆参数结构体。
#[allow(clippy::too_many_arguments)]
pub(crate) fn place_tray_menu(
    icon_rect: Option<RECT>,
    cursor: POINT,
    menu_w: i32,
    menu_h: i32,
    work: &RECT,
    gap: i32,
    margin: i32,
    taskbar_edge: Option<Edge>,
) -> (i32, i32) {
    let min_x = work.left + margin;
    let max_x = (work.right - margin - menu_w).max(min_x);
    let min_y = work.top + margin;
    let max_y = (work.bottom - margin - menu_h).max(min_y);
    let clamp_x = |x: i32| clamp_span(x, min_x, max_x);
    let clamp_y = |y: i32| clamp_span(y, min_y, max_y);

    if let Some(r) = icon_rect
        && r.right > r.left
        && r.bottom > r.top
    {
        let icx = (r.left + r.right) / 2;
        let icy = (r.top + r.bottom) / 2;
        let edge = taskbar_edge.unwrap_or_else(|| {
            let dl = (icx - work.left).abs();
            let dr = (work.right - icx).abs();
            let dt = (icy - work.top).abs();
            let db = (work.bottom - icy).abs();
            if dt <= db && dt <= dl && dt <= dr {
                Edge::Top
            } else if db <= dl && db <= dr {
                Edge::Bottom
            } else if dl <= dr {
                Edge::Left
            } else {
                Edge::Right
            }
        });
        return match edge {
            Edge::Bottom => {
                let mut y = r.top - gap - menu_h;
                if y < min_y {
                    y = r.bottom + gap;
                }
                (clamp_x(icx - menu_w / 2), clamp_y(y))
            }
            Edge::Top => {
                let mut y = r.bottom + gap;
                if y + menu_h > work.bottom - margin {
                    y = r.top - gap - menu_h;
                }
                (clamp_x(icx - menu_w / 2), clamp_y(y))
            }
            Edge::Left => {
                let mut x = r.right + gap;
                if x + menu_w > work.right - margin {
                    x = r.left - gap - menu_w;
                }
                (clamp_x(x), clamp_y(icy - menu_h / 2))
            }
            Edge::Right => {
                let mut x = r.left - gap - menu_w;
                if x < min_x {
                    x = r.right + gap;
                }
                (clamp_x(x), clamp_y(icy - menu_h / 2))
            }
        };
    }

    let mut x = cursor.x + gap;
    if x + menu_w > work.right - margin {
        x = cursor.x - gap - menu_w;
    }
    let mut y = cursor.y + gap;
    if y + menu_h > work.bottom - margin {
        y = cursor.y - gap - menu_h;
    }
    (clamp_x(x), clamp_y(y))
}

/// 屏幕坐标 → 托盘菜单行下标（0..6）。v2.2 §7.6：6 个 34px 热区两两不相交，纯包含判断。
fn tray_hit_item(layout: &Layout, win_x: i32, win_y: i32, sx: i32, sy: i32) -> Option<usize> {
    let s = layout.scale;
    let lx = (sx - win_x) as f32 / s - crate::glass_menu::OFF_X;
    let ly = (sy - win_y) as f32 / s - crate::glass_menu::OFF_Y;
    if !(0.0..crate::glass_menu::TRAY_MENU_W).contains(&lx) || !(0.0..crate::glass_menu::TRAY_MENU_H).contains(&ly) {
        return None;
    }
    layout
        .hits
        .iter()
        .position(|r| lx >= r.x && lx < r.x + r.w && ly >= r.y && ly < r.y + r.h)
}

/// ↑/↓ 在 6 个入口间循环移动（托盘菜单 6 项恒可用，无禁用项）。
fn move_tray_focus(focus: Option<usize>, dir: i32) -> Option<usize> {
    let n = TRAY_ACTIONS.len() as i32;
    let step = if dir >= 0 { 1 } else { -1 };
    match focus {
        Some(f) if f < 6 => Some(((f as i32 + step).rem_euclid(n)) as usize),
        _ => Some(if step > 0 { 0 } else { 5 }),
    }
}

// ===========================================================================
// 会话状态
// ===========================================================================

struct Session {
    hwnd: HWND,
    ui: TrayPaintState,
    effect: Effect,
    /// v2.4：兄弟底板窗（仅 Glass / Frosted 档存在；Solid 档为 None）。
    backdrop: Option<MenuBackdrop>,
    frame: Vec<u32>,
    done: Option<CloseReason>,
    closing: Option<Closing>,
    failed: Option<&'static str>,
    fg_initial: HWND,
    t0: Instant,
    open_at: Instant,
    opened_done: bool,
    tier: meowody_core::appearance::MotionTier,
    reduced: bool,
    instant: bool,
    action_dispatched: bool,
    timer_ms: u32,
    space_latched: bool,
    last_mouse: POINT,
    win_x: i32,
    win_y: i32,
    menu_screen: RECT,
    mouse_hook: Option<HHOOK>,
    keyboard_hook: Option<HHOOK>,
    timer: usize,
    using_hook: bool,
    poll_prev: [bool; 3],
    poll_esc: bool,
    poll_tab: bool,
    poll_keys: [bool; 9],
    poll_pos: POINT,
    last_poll: Instant,
}

unsafe impl Send for Session {}

impl MenuSessionState for Session {
    fn runtime() -> &'static MenuRuntime<Self> {
        &RUNTIME
    }

    fn hwnd(&self) -> HWND {
        self.hwnd
    }

    fn is_finished(&self) -> bool {
        self.done.is_some() || self.closing.is_some()
    }

    fn mark_deactivate(&mut self) {
        self.done = Some(CloseReason::Deactivate);
    }
}

/// 托盘菜单独占的全局运行时（窗口类 / 会话 / 输入队列 / 钩子与右键菜单互不共享）。
static RUNTIME: MenuRuntime<Session> = MenuRuntime::new();

fn current_alpha(s: &Session, now: Instant) -> f32 {
    common_alpha(AnimFrame {
        instant: s.instant,
        reduced: s.reduced,
        closing: s.closing,
        opened_done: s.opened_done,
        open_at: s.open_at,
        now,
    })
}

fn current_offset_px(s: &Session, now: Instant) -> i32 {
    // 托盘从锚点下方向下展开（初始在上方 -3px 并落回 0），与右键「上升 3px」相反。
    common_offset_px(
        AnimFrame {
            instant: s.instant,
            reduced: s.reduced,
            closing: s.closing,
            opened_done: s.opened_done,
            open_at: s.open_at,
            now,
        },
        s.ui.layout.scale,
        -OPEN_RISE,
    )
}

fn present_current(s: &mut Session, alpha: f32) -> bool {
    if s.hwnd.0.is_null() {
        return true;
    }
    let now = Instant::now();
    let mut px = s.frame.clone();
    scale_alpha(&mut px, alpha);
    let dy_px = current_offset_px(s, now);
    // v2.4：底板窗每帧跟随菜单面板（入场 / 关闭同一位移；宽度高度与圆角不变）。
    let hide_backdrop = s.closing.is_some() && alpha <= 0.02;
    if s.effect != Effect::Solid {
        let (bx, by, _, _) = panel_screen_rect(s.win_x, s.win_y, &s.ui.layout, dy_px);
        if let Some(backdrop) = s.backdrop.as_mut() {
            backdrop.follow(bx, by);
            if hide_backdrop {
                backdrop.hide();
            }
        }
    }
    if paint::present_layered(
        s.hwnd,
        Some((s.win_x, s.win_y + dy_px)),
        s.ui.layout.win_w,
        s.ui.layout.win_h,
        &px,
    ) {
        return true;
    }
    if s.effect != Effect::Solid {
        // v2.4：呈现失败时底板窗一并撤掉，退回不透明实底（绝不静默留一块空底板）。
        s.effect = Effect::Solid;
        drop(s.backdrop.take());
        s.ui.base = paint::build_tray_base(&s.ui.layout, s.ui.theme, Effect::Solid);
        s.frame = paint::render_tray_frame(&mut s.ui);
        let mut px2 = s.frame.clone();
        scale_alpha(&mut px2, alpha);
        if paint::present_layered(
            s.hwnd,
            Some((s.win_x, s.win_y + dy_px)),
            s.ui.layout.win_w,
            s.ui.layout.win_h,
            &px2,
        ) {
            return true;
        }
    }
    s.failed = Some("present");
    // P1-15：动作已定（选中投递后 / 淡出中的挂起选中）时不得把 `done` 覆盖成
    // Cancel——否则 finish() 会因 `failed` 返回 Failed，宿主随即弹原生回退菜单，
    // 造成「动作已生效 + 回退菜单再执行一次」的双执行。
    if s.done.is_none() {
        s.done = Some(CloseReason::Cancel);
    }
    false
}

fn render_and_present(s: &mut Session) {
    s.frame = paint::render_tray_frame(&mut s.ui);
    let alpha = current_alpha(s, Instant::now());
    present_current(s, alpha);
}

fn set_model(s: &mut Session, model: TrayMenuModel) {
    if s.ui.model == model {
        return;
    }
    s.ui.model = model;
    render_and_present(s);
}

fn request_close(s: &mut Session, reason: CloseReason) {
    if s.closing.is_some() || s.done.is_some() {
        return;
    }
    let now = Instant::now();
    let from_alpha = current_alpha(s, now);
    let from_offset_px = current_offset_px(s, now);
    s.done = Some(reason);
    if !s.instant {
        s.closing = Some(Closing {
            select: None,
            started: now,
            from_alpha,
            from_offset_px,
        });
    }
}

fn select_item(s: &mut Session, i: usize) {
    if i >= TRAY_ACTIONS.len() {
        return;
    }
    s.ui.pressed = None;
    s.ui.focus = Some(i);
    s.ui.focus_visible = true;
    let now = Instant::now();
    let from_alpha = current_alpha(s, now);
    let from_offset_px = current_offset_px(s, now);
    s.done = Some(CloseReason::Item(i));
    if !s.instant {
        s.closing = Some(Closing {
            select: Some(i),
            started: now,
            from_alpha,
            from_offset_px,
        });
    }
    render_and_present(s);
}

fn release_input_hooks(s: &mut Session) {
    release_hooks::<Session>(&mut s.mouse_hook, &mut s.keyboard_hook, &mut s.using_hook);
}

fn process_key(s: &mut Session, vk: u32) {
    if s.closing.is_some() || s.done.is_some() {
        return;
    }
    match vk {
        KEY_ESCAPE => request_close(s, CloseReason::Escape),
        KEY_UP | KEY_DOWN | KEY_TAB | KEY_TAB_BACK | KEY_HOME | KEY_END => {
            let next = match vk {
                KEY_UP | KEY_TAB_BACK => move_tray_focus(s.ui.focus, -1),
                KEY_DOWN | KEY_TAB => move_tray_focus(s.ui.focus, 1),
                KEY_HOME => Some(0),
                KEY_END => Some(5),
                _ => unreachable!(),
            };
            s.ui.focus = next;
            s.ui.hover = None;
            s.ui.last_input = ActiveInput::Keyboard;
            s.ui.focus_visible = true;
            render_and_present(s);
        }
        KEY_RETURN | KEY_SPACE => {
            if vk == KEY_SPACE {
                if s.space_latched {
                    return;
                }
                s.space_latched = true;
            }
            let target = s.ui.focus.unwrap_or(0).min(5);
            s.ui.last_input = ActiveInput::Keyboard;
            s.ui.hover = None;
            s.ui.focus_visible = true;
            select_item(s, target);
        }
        // 托盘菜单不绑定 ←/→（不切歌、不误触播放控制）。
        KEY_LEFT | KEY_RIGHT => {}
        _ => {}
    }
}

fn process_event(s: &mut Session, ev: InputEvent) {
    if let InputKind::KeyUp(vk) = ev.kind {
        if vk == KEY_SPACE {
            s.space_latched = false;
        }
        return;
    }
    match ev.kind {
        InputKind::Key(vk) => {
            process_key(s, vk);
            return;
        }
        InputKind::KeyBackTab => {
            process_key(s, KEY_TAB_BACK);
            return;
        }
        _ => {}
    }
    if s.closing.is_some() || s.done.is_some() {
        return;
    }
    let inside_menu = pt_in_rect(&s.menu_screen, ev.x, ev.y);
    let item = if inside_menu {
        tray_hit_item(&s.ui.layout, s.win_x, s.win_y, ev.x, ev.y)
    } else {
        None
    };
    match ev.kind {
        InputKind::Move => {
            if !mouse_move_exceeds_threshold(&s.ui.layout, s.last_mouse, POINT { x: ev.x, y: ev.y }) {
                return;
            }
            s.last_mouse = POINT { x: ev.x, y: ev.y };
            let mut changed = false;
            if s.ui.hover != item {
                s.ui.hover = item;
                changed = true;
            }
            if s.ui.last_input != ActiveInput::Mouse {
                s.ui.last_input = ActiveInput::Mouse;
                changed = true;
            }
            if let Some(pi) = s.ui.pressed
                && !press_within_hysteresis(&s.ui.layout, s.win_x, s.win_y, pi, ev.x, ev.y)
            {
                s.ui.pressed = None;
                changed = true;
            }
            if changed {
                render_and_present(s);
            }
        }
        InputKind::LDown => {
            if inside_menu {
                s.ui.last_input = ActiveInput::Mouse;
                s.last_mouse = POINT { x: ev.x, y: ev.y };
                s.ui.focus_visible = false;
                if let Some(i) = item {
                    s.ui.pressed = Some(i);
                    s.ui.hover = Some(i);
                    s.ui.focus = Some(i);
                } else {
                    s.ui.pressed = None;
                }
                render_and_present(s);
            } else {
                request_close(s, CloseReason::Outside);
            }
        }
        InputKind::LUp => {
            if let Some(pi) = s.ui.pressed.take() {
                if item == Some(pi) || press_within_hysteresis(&s.ui.layout, s.win_x, s.win_y, pi, ev.x, ev.y) {
                    select_item(s, pi);
                } else {
                    render_and_present(s);
                }
            } else if !inside_menu {
                request_close(s, CloseReason::Outside);
            }
        }
        InputKind::RDown | InputKind::MDown | InputKind::XDown => {
            if inside_menu {
                request_close(s, CloseReason::Cancel);
            } else {
                request_close(s, CloseReason::Outside);
            }
        }
        InputKind::RUp | InputKind::MUp | InputKind::XUp => {
            if !inside_menu {
                request_close(s, CloseReason::Outside);
            }
        }
        InputKind::Key(_) | InputKind::KeyBackTab | InputKind::KeyUp(_) => {}
    }
}

const POLL_KEYS: [(VIRTUAL_KEY, u32); 6] = [
    (VIRTUAL_KEY(0x26), KEY_UP),
    (VIRTUAL_KEY(0x28), KEY_DOWN),
    (VIRTUAL_KEY(0x0D), KEY_RETURN),
    (VIRTUAL_KEY(0x20), KEY_SPACE),
    (VIRTUAL_KEY(0x24), KEY_HOME),
    (VIRTUAL_KEY(0x23), KEY_END),
];

/// 轮询回退路径的按键启用规则：与键盘钩子（`keyboard_hook_proc` 的 `!alt` 分支）一致，
/// Alt 按下期间所有菜单键都放行给系统——否则兜底路径会把 Alt+Tab 当成菜单内的 Tab
/// 先移动焦点，再让系统切走。
fn poll_key_enabled(raw_down: bool, alt: bool) -> bool {
    raw_down && !alt
}

fn poll_fallback(s: &mut Session, events: &mut Vec<InputEvent>) {
    let mut pos = POINT::default();
    let got = unsafe { GetCursorPos(&mut pos).is_ok() };
    if got && (pos.x != s.poll_pos.x || pos.y != s.poll_pos.y) {
        s.poll_pos = pos;
        events.push(InputEvent {
            kind: InputKind::Move,
            x: pos.x,
            y: pos.y,
        });
    }
    let (x, y) = (pos.x, pos.y);
    let now = unsafe { [key_down(VK_LBUTTON), key_down(VK_RBUTTON), key_down(VK_MBUTTON)] };
    let prev = s.poll_prev;
    s.poll_prev = now;
    for (i, kind_down) in [InputKind::LDown, InputKind::RDown, InputKind::MDown]
        .into_iter()
        .enumerate()
    {
        if now[i] != prev[i] {
            let kind = if now[i] {
                kind_down
            } else {
                match i {
                    0 => InputKind::LUp,
                    1 => InputKind::RUp,
                    _ => InputKind::MUp,
                }
            };
            events.push(InputEvent { kind, x, y });
        }
    }
    let alt = unsafe { (GetAsyncKeyState(0x12) as u16 & 0x8000) != 0 };
    let esc_down = poll_key_enabled(unsafe { key_down(VK_ESCAPE) }, alt);
    if esc_down && !s.poll_esc {
        events.push(InputEvent {
            kind: InputKind::Key(KEY_ESCAPE),
            x: 0,
            y: 0,
        });
    }
    s.poll_esc = esc_down;
    let tab_down = poll_key_enabled(unsafe { key_down(VIRTUAL_KEY(KEY_TAB as u16)) }, alt);
    if tab_down && !s.poll_tab {
        let kind = if unsafe { key_down(VK_SHIFT) } {
            InputKind::KeyBackTab
        } else {
            InputKind::Key(KEY_TAB)
        };
        events.push(InputEvent { kind, x: 0, y: 0 });
    }
    s.poll_tab = tab_down;
    for (i, (vk, code)) in POLL_KEYS.iter().enumerate() {
        let down = poll_key_enabled(unsafe { key_down(*vk) }, alt);
        if down && !s.poll_keys[i] {
            events.push(InputEvent {
                kind: InputKind::Key(*code),
                x: 0,
                y: 0,
            });
        } else if !down && s.poll_keys[i] && *code == KEY_SPACE {
            events.push(InputEvent {
                kind: InputKind::KeyUp(KEY_SPACE),
                x: 0,
                y: 0,
            });
        }
        s.poll_keys[i] = down;
    }
}

fn step(host: &mut dyn TrayMenuHost) -> bool {
    let tick = RUNTIME.tick_pending.swap(false, Ordering::SeqCst);
    let mut events = RUNTIME.drain_queue();

    let (alive, pumpable) = {
        let mut g = match RUNTIME.session.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        let Some(s) = g.as_mut() else {
            return false;
        };
        if tick && s.closing.is_none() && s.done.is_none() {
            if !s.using_hook {
                poll_fallback(s, &mut events);
            }
            let fg = unsafe { GetForegroundWindow() };
            if fg != s.fg_initial {
                request_close(s, CloseReason::Deactivate);
            }
        }
        for ev in events {
            if s.closing.is_some() || s.done.is_some() {
                break;
            }
            process_event(s, ev);
        }
        // P1-15：`pumpable` 单独记账——关闭淡出期间（`closing.is_some()`，此时 `done`
        // 已是 Some）也要保活：模块文档承诺每 ~16 ms 调用一次 menu_pump，原先
        // `alive` 把淡出的 ≤100 ms 也挡住了，媒体条整个冻结。
        (
            s.done.is_none() && s.closing.is_none(),
            s.done.is_none() || s.closing.is_some(),
        )
    };
    sync_timer_period();

    // v2.1 U1：选中动作立即投递 + 关闭期释放输入钩子（不等尾帧）。
    let pending_action = {
        let mut g = match RUNTIME.session.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        if let Some(s) = g.as_mut() {
            if let Some(CloseReason::Item(i)) = s.done
                && !s.action_dispatched
            {
                s.action_dispatched = true;
                release_input_hooks(s);
                Some(TRAY_ACTIONS[i.min(TRAY_ACTIONS.len() - 1)])
            } else {
                None
            }
        } else {
            None
        }
    };
    if let Some(a) = pending_action {
        host.tray_menu_action(a);
    }

    if alive && tick {
        let due = RUNTIME
            .session
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|s| s.last_poll.elapsed() >= POLL_INTERVAL))
            .unwrap_or(false);
        if due {
            host.tray_menu_tick();
            let model = host.tray_menu_model();
            let mut g = match RUNTIME.session.lock() {
                Ok(g) => g,
                Err(_) => return false,
            };
            if let Some(s) = g.as_mut() {
                s.last_poll = Instant::now();
                set_model(s, model);
            }
        }
    }
    // P1-15：关闭淡出期间也要保活——模块文档承诺每 ~16 ms 调用一次 menu_pump，
    // 原先 `alive` 把淡出的 ≤220 ms 也挡住了，媒体条整个冻结。
    if pumpable {
        host.menu_pump();
    }

    let cont = {
        let mut g = match RUNTIME.session.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        let Some(s) = g.as_mut() else {
            return false;
        };
        let now = Instant::now();
        if let Some(c) = s.closing {
            let t = if s.instant {
                1.0
            } else {
                progress_between(c.started, now, if s.reduced { REDUCED_CLOSE_MS } else { CLOSE_MS })
            };
            if t >= 1.0 {
                s.closing = None;
                if let Some(c) = c.select {
                    s.done = Some(CloseReason::Item(c));
                }
                false
            } else {
                let alpha = current_alpha(s, now);
                present_current(s, alpha);
                s.failed.is_none()
            }
        } else if s.done.is_some() {
            false
        } else {
            if !s.opened_done {
                let t = if s.instant {
                    1.0
                } else {
                    progress_between(s.open_at, now, if s.reduced { REDUCED_OPEN_MS } else { OPEN_MS })
                };
                if t >= 1.0 {
                    s.opened_done = true;
                    present_current(s, 1.0);
                } else {
                    let alpha = current_alpha(s, now);
                    present_current(s, alpha);
                }
            }
            s.failed.is_none()
        }
    };
    sync_timer_period();
    cont
}

fn sync_timer_period() {
    let patch = match RUNTIME.session.lock() {
        Ok(g) => g.as_ref().and_then(|s| {
            let hz = crate::wait::FrameClock::new(s.hwnd).refresh_hz();
            let want = menu_tick_ms(s.tier, s.opened_done, s.closing.is_some(), hz);
            if want != s.timer_ms { Some((s.hwnd, want)) } else { None }
        }),
        Err(_) => None,
    };
    if let Some((hwnd, want)) = patch {
        let ok = unsafe { SetTimer(Some(hwnd), TIMER_ID, want, None) } != 0;
        if ok
            && let Ok(mut g) = RUNTIME.session.lock()
            && let Some(s) = g.as_mut()
            && s.hwnd == hwnd
        {
            s.timer_ms = want;
        }
    }
}

unsafe extern "system" fn tray_menu_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { crate::menu_common::menu_wndproc::<Session>(hwnd, msg, wparam, lparam) }
}
// ===========================================================================
// 打开 / 消息循环 / 收尾
// ===========================================================================

fn begin(
    host: &mut dyn TrayMenuHost,
    owner: HWND,
    icon_rect: Option<RECT>,
    taskbar_edge: Option<Edge>,
    t0: Instant,
) -> Result<(), &'static str> {
    unsafe { begin_inner(host, owner, icon_rect, taskbar_edge, t0) }
}

unsafe fn begin_inner(
    host: &mut dyn TrayMenuHost,
    owner: HWND,
    icon_rect: Option<RECT>,
    taskbar_edge: Option<Edge>,
    t0: Instant,
) -> Result<(), &'static str> {
    unsafe {
        if RUNTIME.is_busy() {
            return Err("session_lock");
        }
        if injected_failure("create_window") {
            info!("tray_menu error=create_window injected=true");
            return Err("create_window");
        }

        let mut cursor = POINT::default();
        let got_cursor = GetCursorPos(&mut cursor).is_ok();
        let icon_valid = icon_rect.is_some_and(|r| r.right > r.left && r.bottom > r.top);
        let anchor = if let Some(r) = icon_rect.filter(|_| icon_valid) {
            POINT {
                x: (r.left + r.right) / 2,
                y: (r.top + r.bottom) / 2,
            }
        } else if got_cursor {
            cursor
        } else {
            POINT { x: 0, y: 0 }
        };

        let (work, dpi) = monitor_work_area_and_dpi(anchor);

        let layout = Layout::compute_tray(dpi);
        let gap = (CURSOR_GAP * layout.scale).round() as i32;
        let margin = (WORK_MARGIN * layout.scale).round() as i32;
        let (menu_x, menu_y) = place_tray_menu(
            icon_rect,
            if got_cursor { cursor } else { anchor },
            layout.menu_w,
            layout.menu_h,
            &work,
            gap,
            margin,
            taskbar_edge,
        );
        let win_x = menu_x - layout.off_x;
        let win_y = menu_y - layout.off_y;

        let theme = if host.menu_is_dark() { Theme::Dark } else { Theme::Light };
        let tier = host.menu_motion_tier();
        let reduced = tier != meowody_core::appearance::MotionTier::Full;
        let instant = tier == meowody_core::appearance::MotionTier::Instant;
        let model = host.tray_menu_model();
        let model_visible = model.visible;
        let requested_mode = host.menu_backdrop_mode();
        let dy0 = initial_offset_px(reduced, layout.scale, -OPEN_RISE);

        // v2.4：与右键菜单同一管线——按「系统条件 + 用户档位」决策，玻璃 / 磨砂档挂兄弟底板窗；
        // 路线 A → B 都失败时降级实底并记 fallback reason=backdrop-window（不静默）。
        let (mut effect, mut fallback_reason) = resolve_effect(
            env_flag("MEOWODY_GLASS_FORCE_SOLID") || env_flag("MEOWODY_TRAY_FORCE_SOLID"),
            requested_mode,
        );
        let mut backdrop: Option<MenuBackdrop> = None;
        if effect != Effect::Solid {
            let (bx, by, _, _) = panel_screen_rect(win_x, win_y, &layout, dy0);
            match create_menu_backdrop(
                bx,
                by,
                &layout,
                requested_mode,
                theme == Theme::Dark,
                "tray_menu",
                "MEOWODY_TRAY",
            ) {
                Ok(b) => backdrop = Some(b),
                Err(_) => {
                    effect = Effect::Solid;
                    fallback_reason = Some("backdrop-window");
                }
            }
        }
        let base = paint::build_tray_base(&layout, theme, effect);
        if let Some(reason) = fallback_reason {
            info!("tray_menu fallback reason={reason}");
        }

        let initial_hover = if got_cursor {
            tray_hit_item(&layout, win_x, win_y, cursor.x, cursor.y)
        } else {
            None
        };
        let mut ui = TrayPaintState {
            layout,
            theme,
            base,
            model,
            text_cache: TextCache::new(),
            hover: initial_hover,
            pressed: None,
            focus: None,
            focus_visible: false,
            last_input: ActiveInput::Mouse,
        };

        let (hwnd, hinstance) =
            create_menu_window::<Session>(CLASS_NAME, tray_menu_wndproc, owner, win_x, win_y, &layout, "tray_menu")?;

        let fg_before = GetForegroundWindow();
        let open_at = Instant::now();

        let frame = paint::render_tray_frame(&mut ui);
        let mut first_frame = frame.clone();
        let initial_alpha = if instant { 1.0 } else { 0.0 };
        let first_present_ok = if injected_failure("first_present") {
            false
        } else {
            present_first_frame(hwnd, win_x, win_y, &layout, &mut first_frame, initial_alpha, dy0)
        };
        if !first_present_ok {
            let _ = DestroyWindow(hwnd);
            drop(backdrop);
            info!("tray_menu error=present");
            return Err("first_present");
        }
        // 底板窗先显、菜单窗后显：后者以 HWND_TOPMOST 置顶，正好压在底板窗上方。
        if let Some(b) = backdrop.as_ref() {
            b.show();
        }
        show_no_activate(hwnd);
        let open_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let fg_after = GetForegroundWindow();

        let (mut mouse_hook, mut keyboard_hook, using_hook) = install_input_hooks::<Session>(hinstance, hwnd);
        let timer_ms = menu_tick_ms(tier, instant, false, crate::wait::FrameClock::new(hwnd).refresh_hz());
        let timer = start_timer_or_cleanup::<Session>(
            hwnd,
            timer_ms,
            TIMER_ID,
            &mut mouse_hook,
            &mut keyboard_hook,
            "tray_menu",
            &mut backdrop,
        )?;

        let menu_screen = RECT {
            left: menu_x,
            top: menu_y,
            right: menu_x + layout.menu_w,
            bottom: menu_y + layout.menu_h,
        };
        let mut session = Session {
            hwnd,
            ui,
            effect,
            backdrop,
            frame,
            done: None,
            closing: None,
            failed: None,
            fg_initial: fg_before,
            t0,
            open_at,
            opened_done: instant,
            tier,
            reduced,
            instant,
            action_dispatched: false,
            timer_ms,
            space_latched: false,
            last_mouse: if got_cursor { cursor } else { anchor },
            win_x,
            win_y,
            menu_screen,
            mouse_hook,
            keyboard_hook,
            timer,
            using_hook,
            poll_prev: [false; 3],
            poll_esc: false,
            poll_tab: false,
            poll_keys: [false; 9],
            poll_pos: if got_cursor { cursor } else { anchor },
            last_poll: Instant::now(),
        };
        {
            let mut g = match RUNTIME.session.lock() {
                Ok(g) => g,
                Err(_) => {
                    cleanup_failed_install::<Session>(
                        hwnd,
                        session.mouse_hook,
                        session.keyboard_hook,
                        timer,
                        TIMER_ID,
                        session.backdrop.take(),
                    );
                    return Err("session_lock");
                }
            };
            *g = Some(session);
        }

        info!(
            "tray_menu show theme={} effect={} open_ms={:.1} menu={}x{} at={},{} dpi={} input={} reduced={} visible={} fg_before={:#x} fg_after={:#x}",
            theme.name(),
            effect.name(),
            open_ms,
            layout.menu_w,
            layout.menu_h,
            menu_x,
            menu_y,
            layout.dpi,
            if using_hook { "hook" } else { "poll" },
            reduced,
            model_visible,
            fg_before.0 as usize,
            fg_after.0 as usize,
        );
        Ok(())
    }
}

fn run_message_loop(host: &mut dyn TrayMenuHost) {
    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        // M-10：`GetMessageW` 返回 0 = 收到 `WM_QUIT`。菜单打开期间用户发出的
        // 退出请求不能被吞掉——重投给宿主主循环后再退出本循环（与
        // `web_settings.rs` / `glass_menu.rs` 的既有惯例一致）。`< 0` 是错误。
        if ret.0 <= 0 {
            if ret.0 == 0 {
                unsafe { PostQuitMessage(msg.wParam.0 as i32) };
            }
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if !step(host) {
            break;
        }
    }
}

fn finish(host: &mut dyn TrayMenuHost) -> MenuOpenOutcome<TrayMenuAction> {
    let sess = match RUNTIME.session.lock() {
        Ok(mut g) => g.take(),
        Err(_) => return MenuOpenOutcome::Failed("session_lock"),
    };
    let Some(sess) = sess else {
        return MenuOpenOutcome::Failed("session_lock");
    };
    // v2.4：先销毁兄弟底板窗，再销毁菜单窗。
    teardown_window::<Session>(
        sess.hwnd,
        sess.mouse_hook,
        sess.keyboard_hook,
        sess.timer,
        TIMER_ID,
        sess.backdrop,
    );

    let ms = sess.t0.elapsed().as_secs_f64() * 1000.0;
    let fg_now = unsafe { GetForegroundWindow() };
    let fg_state = if fg_now == sess.fg_initial {
        "unchanged"
    } else {
        "changed"
    };
    // P1-15：选中动作已定（`CloseReason::Item`）时，收尾阶段的 present 失败
    // 不得判 Failed——宿主会弹原生回退菜单造成动作双执行；以 `done` 为准。
    // 未选中（done = None / Cancel）时的失败照旧返回 Failed，宿主回退原生菜单。
    let done = sess.done.unwrap_or(CloseReason::Deactivate);
    if let Some(reason) = sess.failed
        && !matches!(done, CloseReason::Item(_))
    {
        info!("tray_menu failed reason={reason} ms={ms:.0}");
        return MenuOpenOutcome::Failed(reason);
    }
    match done {
        CloseReason::Item(i) if i < TRAY_ACTIONS.len() => {
            let action = TRAY_ACTIONS[i];
            info!(
                "tray_menu close reason=item action={} ms={:.0} fg={} effect={} visible={}",
                action_key(action),
                ms,
                fg_state,
                sess.effect.name(),
                sess.ui.model.visible
            );
            if !sess.action_dispatched {
                host.tray_menu_action(action);
            }
            MenuOpenOutcome::Chosen(action)
        }
        other => {
            let reason = match other {
                CloseReason::Escape => "esc",
                CloseReason::Outside => "outside",
                CloseReason::Cancel => "cancel",
                _ => "deactivate",
            };
            info!(
                "tray_menu close reason={reason} ms={:.0} fg={} fg0={:#x} fg_now={:#x} effect={}",
                ms,
                fg_state,
                sess.fg_initial.0 as usize,
                fg_now.0 as usize,
                sess.effect.name()
            );
            MenuOpenOutcome::Cancelled
        }
    }
}

// ===========================================================================
// 测试
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::glass_menu::FRect;

    /// M-10 回归：模态菜单循环收到 `WM_QUIT` 必须 `PostQuitMessage` 重投。
    #[test]
    fn message_loop_reposts_wm_quit() {
        let src = include_str!("tray_menu.rs");
        let start = src
            .find("fn run_message_loop(host: &mut dyn TrayMenuHost)")
            .expect("run_message_loop 定义");
        let tail = &src[start..];
        let end = tail.find("\nfn ").unwrap_or(tail.len());
        let body = &tail[..end];
        assert!(
            body.contains("PostQuitMessage(msg.wParam.0 as i32)"),
            "WM_QUIT 必须重投（M-10）"
        );
    }

    /// M-10 回归：`dismiss_overflow` 的排空循环收到 `WM_QUIT` 要重投且**不派发**。
    #[test]
    fn drain_loop_reposts_wm_quit_without_dispatch() {
        let src = include_str!("tray_menu.rs");
        let start = src.find("if msg.message == WM_QUIT").expect("排空循环的 WM_QUIT 分支");
        let rest = &src[start..start + 220];
        assert!(rest.contains("PostQuitMessage"), "必须重投（M-10）");
        // 重投之后、派发之前的顺序：先 break，才不会走到 DispatchMessageW。
        let brk = rest.find("break;").expect("重投后必须 break");
        let dispatch = rest.find("DispatchMessageW").expect("同循环里仍有派发");
        assert!(brk < dispatch, "WM_QUIT 分支必须在派发之前 break");
    }

    /// P1-15 回归：关闭淡出期间也必须保活（`menu_pump` 只由 `pumpable` 守卫）。
    #[test]
    fn menu_pump_keeps_running_during_close_fade() {
        let src = include_str!("tray_menu.rs");
        let start = src.find("fn step(host: &mut dyn TrayMenuHost)").expect("step 定义");
        let tail = &src[start..];
        let end = tail.find("\nfn ").unwrap_or(tail.len());
        let body = &tail[..end];
        // `pumpable` 必须把「关闭淡出中」（done 已定、closing 仍在）也算作可泵：
        // 只写 `s.done.is_none()` 时，淡出期间 done 已是 Some，pumpable 恒 false。
        assert!(
            body.contains("s.done.is_none() || s.closing.is_some()"),
            "pumpable 必须在关闭淡出期间为真（P1-15）"
        );
        assert!(
            body.rfind("if pumpable {")
                .map(|i| body[i..].contains("host.menu_pump()"))
                .unwrap_or(false),
            "menu_pump 必须由 pumpable 守卫（P1-15）"
        );
    }

    /// 轮询回退路径：Alt 按下时任何菜单键都不产生事件（Alt+Tab 先移动焦点即回归）。
    #[test]
    fn poll_key_enabled_ignores_every_key_while_alt_is_down() {
        assert!(!poll_key_enabled(true, true), "Alt 按住时不得发出菜单按键");
        assert!(!poll_key_enabled(false, true));
        assert!(poll_key_enabled(true, false), "无 Alt 时正常发出");
        assert!(!poll_key_enabled(false, false));
    }

    /// Alt 判定必须覆盖 ESC / TAB / POLL_KEYS 全部三条分支（原先只挡了 Space/Return）。
    #[test]
    fn poll_fallback_gates_escape_tab_and_poll_keys_on_alt() {
        let src = include_str!("tray_menu.rs");
        let start = src
            .find("fn poll_fallback(s: &mut Session")
            .expect("poll_fallback 定义");
        let tail = &src[start..];
        let end = tail.find("\nfn ").unwrap_or(tail.len());
        let body = &tail[..end];
        let esc = body
            .find("let esc_down = poll_key_enabled(")
            .expect("ESC 需经 Alt 门控");
        let tab = body
            .find("let tab_down = poll_key_enabled(")
            .expect("TAB 需经 Alt 门控");
        let keys = body
            .find("let down = poll_key_enabled(")
            .expect("POLL_KEYS 需经 Alt 门控");
        assert!(esc < tab && tab < keys, "三条按键分支都必须经 poll_key_enabled");
        assert!(
            !body.contains("if alt && matches!(*code, KEY_SPACE | KEY_RETURN)"),
            "旧的部分按键特判必须删除"
        );
    }

    /// P1-15 回归：选中动作已定时 present 失败不得判 Failed。
    #[test]
    fn finish_prefers_done_over_failed_after_selection() {
        let src = include_str!("tray_menu.rs");
        let start = src.find("fn finish(host: &mut dyn TrayMenuHost)").expect("finish 定义");
        let tail = &src[start..];
        let end = tail.find("\nfn ").unwrap_or(tail.len());
        let body = &tail[..end];
        let failed_check = body.find("if let Some(reason) = sess.failed").expect("failed 检查");
        let rest = &body[failed_check..body.find("match done").expect("done 分派")];
        assert!(
            rest.contains("!matches!(done, CloseReason::Item(_))"),
            "failed 只能在动作未定时返回 Failed（P1-15）"
        );
    }

    fn work_1920_bottom() -> RECT {
        RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        }
    }

    #[test]
    fn batch11_overflow_class_names_matched_exactly() {
        assert!(is_overflow_class_name("TopLevelWindowForOverflowXamlIsland"));
        assert!(is_overflow_class_name("NotifyIconOverflowWindow"));
        assert!(!is_overflow_class_name("Shell_TrayWnd"));
        assert!(!is_overflow_class_name("Shell_SecondaryTrayWnd"));
        assert!(!is_overflow_class_name("Meowody.GlassTrayMenu"));
        assert!(!is_overflow_class_name(""));
    }

    #[test]
    fn batch11_tray_action_labels_and_order_are_frozen() {
        let labels: Vec<&str> = TRAY_ACTIONS.iter().map(|a| a.label()).collect();
        assert_eq!(
            labels,
            vec!["显示媒体条", "设置…", "关于…", "诊断信息…", "打开日志文件夹", "退出"],
            "托盘保留原 6 入口与顺序，不新增播放控制"
        );
        assert_eq!(TRAY_ACTIONS.len(), 6);
    }

    #[test]
    fn batch11_place_bottom_taskbar_anchors_above_icon_and_clamps() {
        let work = work_1920_bottom();
        let icon = RECT {
            left: 1820,
            top: 1052,
            right: 1848,
            bottom: 1080,
        };
        let (x, y) = place_tray_menu(Some(icon), POINT::default(), 296, 304, &work, 8, 8, Some(Edge::Bottom));
        assert!(y + 304 <= icon.top, "底部任务栏菜单必须在图标上方: y={y}");
        assert!(
            x >= work.left + 8 && x + 296 <= work.right - 8,
            "菜单必须完整落在工作区内: x={x}"
        );
        assert!(x + 296 > 1840, "x 应靠近托盘图标");

        // 靠近左边缘时向左贴齐工作区但不越界。
        let icon_left = RECT {
            left: 4,
            top: 1052,
            right: 32,
            bottom: 1080,
        };
        let (x2, y2) = place_tray_menu(
            Some(icon_left),
            POINT::default(),
            296,
            304,
            &work,
            8,
            8,
            Some(Edge::Bottom),
        );
        assert_eq!(x2, work.left + 8);
        assert!(y2 + 304 <= icon_left.top);
    }

    #[test]
    fn batch11_place_top_and_vertical_taskbars_open_inward() {
        // 顶部任务栏：向下展开。
        let icon_top = RECT {
            left: 800,
            top: 0,
            right: 828,
            bottom: 28,
        };
        let work_top = RECT {
            left: 0,
            top: 40,
            right: 1920,
            bottom: 1080,
        };
        let (_, y_top) = place_tray_menu(
            Some(icon_top),
            POINT::default(),
            296,
            304,
            &work_top,
            8,
            8,
            Some(Edge::Top),
        );
        assert!(y_top >= icon_top.bottom + 8, "顶部任务栏应向下展开: y_top={y_top}");

        // 左侧竖排任务栏：向右展开，垂直方向以图标为中心并夹紧。
        let icon_left = RECT {
            left: 0,
            top: 20,
            right: 48,
            bottom: 48,
        };
        let work_left = RECT {
            left: 48,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let (x_l, y_l) = place_tray_menu(
            Some(icon_left),
            POINT::default(),
            296,
            304,
            &work_left,
            8,
            8,
            Some(Edge::Left),
        );
        assert_eq!(x_l, icon_left.right + 8);
        assert!(y_l >= work_left.top + 8);

        // 右侧竖排任务栏：向左展开。
        let icon_right = RECT {
            left: 1872,
            top: 500,
            right: 1920,
            bottom: 528,
        };
        let work_right = RECT {
            left: 0,
            top: 0,
            right: 1872,
            bottom: 1080,
        };
        let (x_r, y_r) = place_tray_menu(
            Some(icon_right),
            POINT::default(),
            296,
            304,
            &work_right,
            8,
            8,
            Some(Edge::Right),
        );
        assert_eq!(x_r + 296, icon_right.left - 8);
        assert!((y_r + 152 - 514).abs() <= 1);

        // 次显示器负坐标工作区：全部坐标允许为负，仍完整夹紧在工作区内。
        let work_secondary = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1040,
        };
        let icon_sec = RECT {
            left: -70,
            top: 1052,
            right: -40,
            bottom: 1080,
        };
        let (xs, ys) = place_tray_menu(
            Some(icon_sec),
            POINT::default(),
            296,
            304,
            &work_secondary,
            8,
            8,
            Some(Edge::Bottom),
        );
        assert!(xs >= -1920 + 8 && xs + 296 <= -8);
        assert!(ys + 304 <= icon_sec.top);
    }

    #[test]
    fn batch11_place_fallback_cursor_and_tiny_work_area_never_panic() {
        let work = work_1920_bottom();
        let (x, y) = place_tray_menu(None, POINT { x: 1900, y: 1020 }, 296, 304, &work, 8, 8, None);
        assert!(x + 296 <= work.right - 8 && y + 304 <= work.bottom - 8);
        let tiny = RECT {
            left: 0,
            top: 0,
            right: 200,
            bottom: 200,
        };
        let (tx, ty) = place_tray_menu(None, POINT { x: 50, y: 50 }, 296, 304, &tiny, 8, 8, Some(Edge::Bottom));
        assert_eq!((tx, ty), (8, 8));
    }

    #[test]
    fn batch11_tray_hit_test_core_dividers_and_outside() {
        let layout = Layout::compute_tray(96);
        let win_x = 100 - layout.off_x;
        let win_y = 200 - layout.off_y;
        // 每行视觉中心命中对应下标。
        for (i, r) in layout.tray_rows.iter().enumerate() {
            let cx = win_x + ((r.x + 100.0) * 1.0) as i32 + layout.off_x;
            let cy = win_y + (r.y + r.h * 0.5) as i32 + layout.off_y;
            assert_eq!(tray_hit_item(&layout, win_x, win_y, cx, cy), Some(i), "row {i}");
        }
        // 头部、分隔线与菜单外点击不返回行下标（菜单头不可误触动作，分隔线不可误触退出）。
        let header_pt = (win_x + layout.off_x + 50, win_y + layout.off_y + 30);
        assert_eq!(tray_hit_item(&layout, win_x, win_y, header_pt.0, header_pt.1), None);
        assert_eq!(tray_hit_item(&layout, win_x, win_y, win_x - 5, win_y + 50), None);
        for div in layout.tray_dividers {
            let dx = win_x + layout.off_x + (div.x + div.w * 0.5) as i32;
            let dy = win_y + layout.off_y + (div.y + 0.5) as i32;
            assert_eq!(
                tray_hit_item(&layout, win_x, win_y, dx, dy),
                None,
                "分隔线 y={} 中心不得命中任何行",
                div.y
            );
        }

        // 高 DPI（144）下同样行矩形命中，证明 DPI 缩放一致。
        let l144 = Layout::compute_tray(144);
        assert_eq!(l144.menu_w, 444);
        assert_eq!(l144.menu_h, 456);
        assert!((l144.tray_rows[5].y - 264.0).abs() < 0.01, "逻辑行矩形不随 DPI 改变");
        let wx = 500 - l144.off_x;
        let wy = 600 - l144.off_y;
        let r5 = l144.tray_rows[5];
        let sx = wx + l144.off_x + (r5.x * 1.5) as i32 + 150;
        let sy = wy + l144.off_y + ((r5.y + r5.h * 0.5) * 1.5) as i32;
        assert_eq!(tray_hit_item(&l144, wx, wy, sx, sy), Some(5));
    }

    #[test]
    fn batch11_focus_wraps_six_items_and_never_selects_disabled() {
        assert_eq!(move_tray_focus(None, 1), Some(0));
        assert_eq!(move_tray_focus(None, -1), Some(5));
        assert_eq!(move_tray_focus(Some(5), 1), Some(0));
        assert_eq!(move_tray_focus(Some(0), -1), Some(5));
        assert_eq!(move_tray_focus(Some(3), 1), Some(4));
    }

    fn render_with(
        model: TrayMenuModel,
        theme: Theme,
        hover: Option<usize>,
        focus: Option<usize>,
        fv: bool,
    ) -> (Vec<u32>, Layout) {
        let layout = Layout::compute_tray(96);
        let base = paint::build_tray_base(&layout, theme, Effect::Solid);
        let mut ui = TrayPaintState {
            layout,
            theme,
            base,
            model,
            text_cache: TextCache::new(),
            hover,
            pressed: None,
            focus,
            focus_visible: fv,
            last_input: if focus.is_some() && fv {
                ActiveInput::Keyboard
            } else {
                ActiveInput::Mouse
            },
        };
        (paint::render_tray_frame(&mut ui), layout)
    }

    fn region_signature(px: &[u32], layout: &Layout, r: FRect) -> (u64, usize) {
        let s = layout.scale;
        let x0 = ((r.x + crate::glass_menu::OFF_X) * s) as i32;
        let y0 = ((r.y + crate::glass_menu::OFF_Y) * s) as i32;
        let w = (r.w * s) as i32;
        let h = (r.h * s) as i32;
        let mut sum = 0u64;
        let mut count = 0usize;
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                let p = px[y as usize * layout.win_w as usize + x as usize];
                sum = sum.wrapping_add(((p & 0x00ff_ffff) as u64).wrapping_mul((x + y) as u64 + 1));
                count += 1;
            }
        }
        (sum, count)
    }

    #[test]
    fn batch11_checkbox_and_header_reflect_visible_state_in_pixels() {
        for theme in [Theme::Dark, Theme::Light] {
            let (on_px, layout) = render_with(
                TrayMenuModel {
                    visible: true,
                    version: "2.0.0".into(),
                    app_icon: None,
                },
                theme,
                None,
                None,
                false,
            );
            let (off_px, _) = render_with(
                TrayMenuModel {
                    visible: false,
                    version: "2.0.0".into(),
                    app_icon: None,
                },
                theme,
                None,
                None,
                false,
            );
            let cb_rect = FRect {
                x: 17.0,
                y: 64.0,
                w: 16.0,
                h: 16.0,
            };
            let (on_sig, _) = region_signature(&on_px, &layout, cb_rect);
            let (off_sig, _) = region_signature(&off_px, &layout, cb_rect);
            assert_ne!(on_sig, off_sig, "勾选与未勾选的勾选框像素必须不同（{theme:?}）");

            // 勾号中心笔画在 on 时是 accent_soft，off 时只剩面板底色。
            let s = layout.scale;
            let cx = ((17.0 + 8.0 + crate::glass_menu::OFF_X) * s) as usize;
            let cy = ((64.0 + 8.0 + crate::glass_menu::OFF_Y) * s) as usize;
            let idx = cy * layout.win_w as usize + cx;
            assert_ne!(on_px[idx], off_px[idx], "勾选中心像素必须改变");

            // 头部右侧状态文字区随显示/隐藏改变。
            let live_rect = FRect {
                x: 196.0,
                y: 16.0,
                w: 90.0,
                h: 16.0,
            };
            let (live_on, _) = region_signature(&on_px, &layout, live_rect);
            let (live_off, _) = region_signature(&off_px, &layout, live_rect);
            assert_ne!(live_on, live_off, "头部状态文案必须随 visible 改变");
        }
    }

    #[test]
    fn batch11_danger_row_and_hover_and_focus_render_without_clipping() {
        let layout = Layout::compute_tray(96);
        assert_eq!(layout.win_w, 376);
        assert_eq!(layout.win_h, 344);
        let (base_px, _) = render_with(TrayMenuModel::default(), Theme::Dark, None, None, false);
        let (hover_px, _) = render_with(TrayMenuModel::default(), Theme::Dark, Some(5), None, false);
        let r5 = layout.tray_rows[5];
        // 退出悬停时行背景有危险底色（与静态底不同）。
        let (b_sig, _) = region_signature(
            &base_px,
            &layout,
            FRect {
                x: r5.x,
                y: r5.y,
                w: r5.w,
                h: 2.0,
            },
        );
        let (h_sig, _) = region_signature(
            &hover_px,
            &layout,
            FRect {
                x: r5.x,
                y: r5.y,
                w: r5.w,
                h: 2.0,
            },
        );
        assert_ne!(b_sig, h_sig, "危险行悬停必须出现 danger_bg 底色");

        let (f_px, _) = render_with(TrayMenuModel::default(), Theme::Light, None, Some(1), true);
        assert!(!f_px.is_empty() && f_px.len() == layout.win_w as usize * layout.win_h as usize);
    }

    fn headless_session(reduced: bool) -> Session {
        let layout = Layout::compute_tray(96);
        let win_w = layout.win_w;
        let win_h = layout.win_h;
        let base = paint::build_tray_base(&layout, Theme::Dark, Effect::Solid);
        let now = Instant::now();
        Session {
            hwnd: HWND(null_mut()),
            ui: TrayPaintState {
                layout,
                theme: Theme::Dark,
                base,
                model: TrayMenuModel::default(),
                text_cache: TextCache::new(),
                hover: None,
                pressed: None,
                focus: None,
                focus_visible: false,
                last_input: ActiveInput::Mouse,
            },
            effect: Effect::Solid,
            backdrop: None,
            frame: Vec::new(),
            done: None,
            closing: None,
            failed: None,
            fg_initial: HWND(null_mut()),
            t0: now,
            open_at: now,
            opened_done: true,
            tier: if reduced {
                meowody_core::appearance::MotionTier::Reduced
            } else {
                meowody_core::appearance::MotionTier::Full
            },
            reduced,
            instant: false,
            action_dispatched: false,
            timer_ms: 50,
            space_latched: false,
            last_mouse: POINT::default(),
            win_x: 0,
            win_y: 0,
            menu_screen: RECT {
                left: 0,
                top: 0,
                right: win_w,
                bottom: win_h,
            },
            mouse_hook: None,
            keyboard_hook: None,
            timer: 0,
            using_hook: false,
            poll_prev: [false; 3],
            poll_esc: false,
            poll_tab: false,
            poll_keys: [false; 9],
            poll_pos: POINT::default(),
            last_poll: now,
        }
    }

    fn ev(kind: InputKind, x: i32, y: i32) -> InputEvent {
        InputEvent { kind, x, y }
    }

    #[test]
    fn batch11_keyboard_tab_shift_tab_wrap_and_lr_ignored() {
        let mut s = headless_session(true);
        process_event(&mut s, ev(InputKind::Key(KEY_DOWN), 0, 0));
        assert_eq!(s.ui.focus, Some(0), "首次 ↓ 落到第 0 项");
        assert!(s.ui.focus_visible);
        process_event(&mut s, ev(InputKind::Key(KEY_TAB), 0, 0));
        assert_eq!(s.ui.focus, Some(1), "Tab 向下");
        process_event(&mut s, ev(InputKind::KeyBackTab, 0, 0));
        assert_eq!(s.ui.focus, Some(0), "Shift+Tab 向上");
        process_event(&mut s, ev(InputKind::KeyBackTab, 0, 0));
        assert_eq!(s.ui.focus, Some(5), "Shift+Tab 从首行循环到末行");
        process_event(&mut s, ev(InputKind::Key(KEY_UP), 0, 0));
        assert_eq!(s.ui.focus, Some(4), "↑ 向上");
        // ← / → 既不切歌也不改变焦点、不关闭菜单（不新增播放控制）。
        process_event(&mut s, ev(InputKind::Key(KEY_LEFT), 0, 0));
        process_event(&mut s, ev(InputKind::Key(KEY_RIGHT), 0, 0));
        assert_eq!(s.ui.focus, Some(4));
        assert!(s.done.is_none());
        // Esc 关闭且不产生动作：v2.1 Reduced 档走 80ms 纯 alpha 淡出（无位移）。
        process_event(&mut s, ev(InputKind::Key(KEY_ESCAPE), 0, 0));
        assert_eq!(s.done, Some(CloseReason::Escape));
        let closing = s.closing.expect("Reduced 档 Esc 仍应启动 80ms 纯 alpha 尾帧");
        assert_eq!(closing.from_alpha, 1.0);
        assert_eq!(closing.from_offset_px, 0, "Reduced 无位移");
    }

    #[test]
    fn batch11_click_row_selects_action_on_lup_and_divider_click_is_noop() {
        let mut s = headless_session(true);
        let layout = Layout::compute_tray(96);
        // 点击第 1 行（设置…）：LDown 不立即执行，LUp 在同一行才激活（按下态即时反馈）。
        let r1 = layout.tray_rows[1];
        let px = layout.off_x + 60;
        let py = layout.off_y + (r1.y + r1.h * 0.5) as i32;
        process_event(&mut s, ev(InputKind::LDown, px, py));
        assert_eq!(s.ui.pressed, Some(1), "按下瞬间进入 pressed 态");
        assert!(s.done.is_none(), "未松开不触发动作（防误触）");
        process_event(&mut s, ev(InputKind::LUp, px, py));
        assert_eq!(s.done, Some(CloseReason::Item(1)));
        assert_eq!(TRAY_ACTIONS[1], TrayMenuAction::OpenSettings);

        // 点击「退出」上方分隔线：不触发任何动作。
        let mut s2 = headless_session(true);
        let div3 = layout.tray_dividers[3];
        let dx = layout.off_x + 80;
        let dy = layout.off_y + div3.y as i32;
        process_event(&mut s2, ev(InputKind::LDown, dx, dy));
        process_event(&mut s2, ev(InputKind::LUp, dx, dy));
        assert!(s2.done.is_none(), "分隔线点击不得触发退出");

        // 菜单外点击关闭（outside），不选中项。
        let mut s3 = headless_session(true);
        process_event(&mut s3, ev(InputKind::LDown, 1000, 1000));
        assert_eq!(s3.done, Some(CloseReason::Outside));

        // v2.1 §4.4：Space / Enter 统一激活当前 focus；focus=None 默认第 0 项「显示媒体条」。
        let mut s4 = headless_session(true);
        process_event(&mut s4, ev(InputKind::Key(KEY_SPACE), 0, 0));
        assert_eq!(s4.ui.focus, Some(0));
        assert_eq!(s4.done, Some(CloseReason::Item(0)));

        let mut s5 = headless_session(true);
        s5.ui.focus = Some(5);
        process_event(&mut s5, ev(InputKind::Key(KEY_RETURN), 0, 0));
        assert_eq!(s5.done, Some(CloseReason::Item(5)));

        // 长按 Space 自动重复只执行一次（latch 直到 KeyUp）。
        let mut s6 = headless_session(true);
        s6.ui.focus = Some(2);
        process_event(&mut s6, ev(InputKind::Key(KEY_SPACE), 0, 0));
        assert_eq!(s6.done, Some(CloseReason::Item(2)));
        process_event(&mut s6, ev(InputKind::KeyUp(KEY_SPACE), 0, 0));
        assert!(!s6.space_latched);
    }

    /// v2.1 U1：打开 70ms 后 request_close——首帧 alpha/offset 与采样点一致，
    /// 后续单调收敛到 0；from_* 为 NaN 安全。
    #[test]
    fn v21_menu_interrupt_at_70ms_closes_from_sampled_alpha_and_offset() {
        use std::time::Duration;
        let mut s = headless_session(false);
        s.ui.layout.scale = 3.0;
        s.opened_done = false;
        let now = Instant::now();
        s.open_at = now - Duration::from_millis(70);
        let sampled_alpha = current_alpha(&s, now);
        let sampled_offset = current_offset_px(&s, now);
        let want_alpha = ease_out(70.0 / OPEN_MS);
        assert!(
            (sampled_alpha - want_alpha).abs() < 0.02,
            "70ms 时开场 alpha 应≈out_cubic(0.5)={want_alpha}，实得 {sampled_alpha}"
        );
        assert!(sampled_offset < 0, "托盘 Full 档 70ms 仍从 −3px 向下落位途中");

        request_close(&mut s, CloseReason::Escape);
        let c = s.closing.expect("Full 档应进入 100ms 尾帧");
        assert!(
            (c.from_alpha - sampled_alpha).abs() < 1.0 / 255.0,
            "关闭首帧 alpha 必须等于采样点（误差 <1/255）：{} vs {}",
            c.from_alpha,
            sampled_alpha
        );
        assert!(
            (c.from_offset_px - sampled_offset).abs() <= 1,
            "offset 与采样点一致（±1px 取整）"
        );
        // 同一时刻首帧 = 采样值。
        assert!((current_alpha(&s, c.started) - c.from_alpha).abs() < 1e-6);
        assert_eq!(current_offset_px(&s, c.started), c.from_offset_px);

        // 后续单调递减到 0。
        let mut prev_a = c.from_alpha;
        let mut prev_off = c.from_offset_px.abs();
        for ms in [16u64, 32, 48, 64, 80, 96, 100, 120] {
            let t = c.started + Duration::from_millis(ms);
            let a = current_alpha(&s, t);
            let off = current_offset_px(&s, t).abs();
            assert!(a <= prev_a + 1e-6, "alpha 必须单调递减：{ms}ms {a} > {prev_a}");
            assert!(off <= prev_off, "offset 必须单调收敛：{ms}ms {off} > {prev_off}");
            if ms >= 100 {
                assert_eq!(a, 0.0, "100ms 后 alpha=0");
                assert_eq!(off, 0, "100ms 后 offset=0");
            }
            prev_a = a;
            prev_off = off;
        }

        // NaN / 非有限 from_* 安全：输出有限值 0，不把 NaN 传给呈现。
        let mut bad = headless_session(false);
        bad.opened_done = false;
        bad.closing = Some(Closing {
            select: None,
            started: now,
            from_alpha: f32::NAN,
            from_offset_px: i32::MAX / 2,
        });
        let a = current_alpha(&bad, now + Duration::from_millis(10));
        let off = current_offset_px(&bad, now + Duration::from_millis(10));
        assert!(
            a.is_finite() && (0.0..=1.0).contains(&a),
            "NaN from_alpha 必须安全：{a}"
        );
        assert!(off.abs() < i32::MAX / 2, "极端 offset 随时间收敛");
    }

    #[test]
    fn v22_tray_home_end_space_latch_and_hit_rects_34px() {
        let layout = Layout::compute_tray(96);
        for i in 0..6 {
            assert_eq!(layout.hits[i], layout.tray_rows[i], "row {i} 的视觉矩形即热区");
            assert_eq!(layout.hits[i].h, 34.0, "row {i} hit height");
            for j in i + 1..6 {
                let (a, b) = (layout.hits[i], layout.hits[j]);
                assert!(!(a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h));
            }
            let r = layout.tray_rows[i];
            assert!((r.y + r.h * 0.5 - (layout.hits[i].y + 17.0)).abs() < 1e-6);
        }
        assert_eq!(
            layout.tray_dividers.iter().map(|d| d.y).collect::<Vec<_>>(),
            vec![48.0, 95.0, 176.0, 257.0]
        );
        let mut s = headless_session(false);
        process_event(&mut s, ev(InputKind::Key(KEY_HOME), 0, 0));
        assert_eq!(s.ui.focus, Some(0));
        assert_eq!(s.ui.last_input, ActiveInput::Keyboard);
        process_event(&mut s, ev(InputKind::Key(KEY_END), 0, 0));
        assert_eq!(s.ui.focus, Some(5));
        // 长按 Space：第二次重复被 latch 吞掉；KeyUp 复位。
        let mut s2 = headless_session(false);
        s2.ui.focus = Some(2);
        process_event(&mut s2, ev(InputKind::Key(KEY_SPACE), 0, 0));
        assert_eq!(s2.done, Some(CloseReason::Item(2)));
        assert!(s2.space_latched);
        process_event(&mut s2, ev(InputKind::Key(KEY_SPACE), 0, 0));
        assert_eq!(s2.done, Some(CloseReason::Item(2)), "重复 Space 不重复选择");
        process_event(&mut s2, ev(InputKind::KeyUp(KEY_SPACE), 0, 0));
        assert!(!s2.space_latched);
        // 鼠标 4 Epx 阈值 + 唯一 active_row。
        let mut s3 = headless_session(false);
        s3.menu_screen = RECT {
            left: 0,
            top: 0,
            right: 376,
            bottom: 344,
        };
        s3.ui.last_input = ActiveInput::Keyboard;
        s3.ui.focus = Some(1);
        s3.ui.focus_visible = true;
        s3.last_mouse = POINT { x: 100, y: 100 };
        process_event(&mut s3, ev(InputKind::Move, 102, 100));
        assert_eq!(s3.ui.last_input, ActiveInput::Keyboard, "<4Epx 忽略");
        let h2 = layout.hits[2];
        let mx = (h2.x + h2.w * 0.5 + crate::glass_menu::OFF_X) as i32;
        let my = (h2.y + h2.h * 0.5 + crate::glass_menu::OFF_Y) as i32;
        process_event(&mut s3, ev(InputKind::Move, mx, my));
        assert_eq!(s3.ui.last_input, ActiveInput::Mouse);
        assert_eq!(s3.ui.active_row(), Some(2));
        assert!(!s3.ui.ring_visible());
        s3.ui.hover = Some(4);
        s3.ui.focus = Some(1);
        assert_eq!(s3.ui.active_row(), Some(4), "active_row 只看 Mouse 的 hover");
        s3.ui.last_input = ActiveInput::Keyboard;
        assert_eq!(s3.ui.active_row(), Some(1), "active_row 只看 Keyboard 的 focus");
    }
}
