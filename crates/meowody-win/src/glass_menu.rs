// SPDX-License-Identifier: GPL-3.0-only
//! 批次 4：媒体条右键菜单——「正在播放的小控制台」。
//!
//! 296×258 逻辑像素的深/浅玻璃面板：封面环 + 「正在播放」卡片（标题/歌手/进度/时间）+
//! 三键播放控制（上一首 / 暂停 / 下一首）+ 设置… / 隐藏媒体条 / 退出 Meowody（v2.3.4 已移除快进/后退）。
//! 视觉采用深/浅两套玻璃菜单配色与尺寸规范：绘制在 [`paint`]，图标在 [`icons`]。
//!
//! 交互（批次 4 全量）：
//! * 鼠标：悬停 / 按下态；点外部、Esc、失焦、右键取消都会关闭；热区补到 ≥44 逻辑像素；
//! * 键盘：↑/↓ 在可操作项间移动（跳过禁用项）、←/→ 切歌、Space 播放/暂停、
//!   Enter 激活、Esc 关闭；焦点态复用整行底色 + 1px 可见焦点环；
//! * 打开期间按 50 ms 节拍回调 [`MenuHost::menu_tick`]：切歌、播放态、进度、封面实时刷新；
//! * 打开期间每个消息节拍（~16 ms）回调 [`MenuHost::menu_pump`]：让宿主在菜单的阻塞消息
//!   循环里继续跑自己的渲染 / 轮询，**媒体条不会因为菜单开着而冻住**（v1.8.1 修复）；
//! * 动效：打开 ~220 ms 淡入 + 3px 上浮，关闭 ~100 ms 淡出；[`MenuHost::menu_reduced_motion`]
//!   为真时即时显隐（不位移、不淡入淡出）；
//! * 主题：深 / 浅由 [`MenuHost::menu_is_dark`] 决定（跟随设置里的配色主题）；
//! * 定位：跟随鼠标（光标右下 8px），右/下边缘翻转，始终完整落在所在显示器工作区；
//! * 玻璃 / 磨砂（v2.4）：菜单窗正后方挂兄弟底板窗（路线 A 合成底板 → B Accent → 实色），
//!   底图由 Windows 合成器每帧实时提供，菜单自己只画薄染色层与内容（不抓屏 / 不冻结帧）；
//!   系统透明效果关 / 高对比度 / 强制实底 / 底板窗创建失败 → 实色回退。
//!
//! 结构：`show(host, owner, cx, cy)` 阻塞运行（内置消息循环）；输入来自低级钩子
//! （WH_MOUSE_LL / WH_KEYBOARD_LL）或钩子不可用时的 `GetAsyncKeyState` 轮询兜底。
//! `SESSION` 只保存菜单自身状态（不含宿主引用）；宿主回调只在 `show` 所在线程、
//! **不持锁**时调用，避免重入。
//!
//! 线程约束：必须在创建 `owner` 的 UI 线程上调用（消息循环、GDI、钩子都绑定在该线程）。

pub(crate) mod icons;
pub(crate) mod paint;

#[cfg(test)]
use std::ptr::null_mut;
use std::sync::atomic::Ordering;
use std::time::Instant;

use tracing::info;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VIRTUAL_KEY, VK_ESCAPE, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, DispatchMessageW, GetCursorPos, GetForegroundWindow, GetMessageW, HHOOK, MSG, PostQuitMessage,
    SetTimer, TranslateMessage,
};
use windows::core::{PCWSTR, w};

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
#[cfg(test)]
use crate::menu_common::{ease_out, is_menu_key};

// ===========================================================================
// 公共 API
// ===========================================================================

/// 菜单项（顺序即菜单顺序：上一首 / 暂停-播放 / 下一首 / 设置… / 隐藏媒体条 / 退出 Meowody）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlassMenuAction {
    Previous,
    TogglePlayPause,
    Next,
    OpenSettings,
    HideMediaBar,
    Quit,
}

impl GlassMenuAction {
    /// 菜单里显示的中文标签。
    pub fn label(self) -> String {
        match self {
            GlassMenuAction::Previous => "上一首".into(),
            GlassMenuAction::TogglePlayPause => "暂停/播放".into(),
            GlassMenuAction::Next => "下一首".into(),
            GlassMenuAction::OpenSettings => "设置…".into(),
            GlassMenuAction::HideMediaBar => "隐藏媒体条".into(),
            GlassMenuAction::Quit => "退出 Meowody".into(),
        }
    }
}

/// 菜单项状态（下标与 [`ACTIONS`] 一致）。
const ACTIONS: [GlassMenuAction; 6] = [
    GlassMenuAction::Previous,
    GlassMenuAction::TogglePlayPause,
    GlassMenuAction::Next,
    GlassMenuAction::OpenSettings,
    GlassMenuAction::HideMediaBar,
    GlassMenuAction::Quit,
];

fn action_key(a: GlassMenuAction) -> &'static str {
    match a {
        GlassMenuAction::Previous => "previous",
        GlassMenuAction::TogglePlayPause => "toggle_play_pause",
        GlassMenuAction::Next => "next",
        GlassMenuAction::OpenSettings => "open_settings",
        GlassMenuAction::HideMediaBar => "hide_media_bar",
        GlassMenuAction::Quit => "quit",
    }
}

/// 菜单宿主：会话层实现它，菜单在打开期间回调取数据 / 执行动作。
///
/// 所有回调都在 `show()` 所在线程、**不持任何菜单锁**时调用。
pub trait MenuHost {
    /// 打开时取一次、打开期间每 50 ms 取一次：当前要展示的媒体状态。
    fn menu_model(&mut self) -> MenuModel;
    /// 打开期间每 50 ms 调一次：刷新宿主自己的媒体快照 / 时间线（结果由 `menu_model` 读走）。
    fn menu_tick(&mut self);
    /// 执行菜单动作。**点击/Enter 选中的项在菜单窗口已收尾之后**调用；
    /// 菜单内即时动作（←/→ 切歌、Space 播放/暂停）在菜单仍打开时调用。
    fn menu_action(&mut self, action: GlassMenuAction);
    /// 是否减少动效（系统「显示动画」关闭 / 远程会话等）→ 不做位移；Reduced 仍做 100/80ms 纯 alpha。
    fn menu_reduced_motion(&mut self) -> bool {
        false
    }
    /// v2.1 Instant 档：完全不播动效（alpha=1、offset=0、动作即时）。
    fn menu_instant(&mut self) -> bool {
        false
    }
    /// v2.1 U7：菜单按实时动效档位驱动开合/定时器；默认回落到旧的两个 bool。
    fn menu_motion_tier(&mut self) -> meowody_core::appearance::MotionTier {
        if self.menu_instant() {
            meowody_core::appearance::MotionTier::Instant
        } else if self.menu_reduced_motion() {
            meowody_core::appearance::MotionTier::Reduced
        } else {
            meowody_core::appearance::MotionTier::Full
        }
    }
    /// 当前配色主题是否深色。
    fn menu_is_dark(&mut self) -> bool {
        true
    }
    /// v2.4：当前「设置 → 背景」档位（玻璃 / 磨砂 / 不透明），决定菜单兄弟底板窗用哪一档。
    ///
    /// 会话层应覆写为内存里的 `settings_backdrop`；默认实现供 demo / 独立运行时使用：
    /// 先读 `MEOWODY_GLASS_BACKDROP`（`glass|frosted|opaque`），再读配置文件，最后回退磨砂。
    fn menu_backdrop_mode(&mut self) -> meowody_core::config::SettingsBackdrop {
        default_menu_backdrop_mode("MEOWODY_GLASS_BACKDROP")
    }
    /// 打开期间每个消息节拍（约 16 ms）调一次：宿主借此在主循环被菜单消息循环占住的
    /// 这段时间里继续跑自己的「保活」工作（渲染媒体条、轮询频谱 / 歌词 / 封面等）。
    ///
    /// `show()` 在调用线程上阻塞跑菜单消息循环，宿主主循环的 tick 停摆；若宿主不做
    /// 任何事，菜单自己会每 50 ms 刷新，但宿主窗口一帧都不重绘（v1.8.0 真机缺陷：
    /// 「右键时整个媒体条暂停住」）。默认空实现（demo / 测试宿主无需保活）。
    fn menu_pump(&mut self) {}
}

/// 菜单中一帧的媒体状态（由 [`MenuHost::menu_model`] 返回）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MenuModel {
    /// 是否有活动媒体会话。
    pub has_session: bool,
    /// 是否正在播放（决定主按钮画暂停还是播放、以及「正在播放 / 已暂停」）。
    pub playing: bool,
    pub title: String,
    pub artist: String,
    /// 当前位置（毫秒）。
    pub position_ms: u64,
    /// 总时长（毫秒）；`has_duration` 为假时界面显示 `00:00` 且进度为 0。
    pub duration_ms: u64,
    pub has_duration: bool,
    pub can_previous: bool,
    pub can_toggle: bool,
    pub can_next: bool,
    /// 封面（已解码 RGBA）；`None` = 无封面占位。
    pub artwork: Option<MenuArtwork>,
    /// v2.1 §4.4：全局快捷键开启时在「隐藏媒体条」行尾显示 `Ctrl+Alt+H`。
    pub hotkeys_enabled: bool,
}

/// v2.1 §4.5：菜单打开结果三态（托盘复用同一泛型）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuOpenOutcome<T> {
    /// 用户选中某项（动作已在确认瞬间投递；返回它仅供日志/测试）。
    Chosen(T),
    /// Esc / 点外 / 失焦 / 取消：**不弹原生回退**。
    Cancelled,
    /// 创建窗口 / 首帧 present / 定时器 / 锁失败：宿主走原生菜单回退。
    Failed(&'static str),
}

impl MenuModel {
    /// 第 `index` 项是否可用（与 [`ACTIONS`] 一一对应：播放控制 / 操作行）。
    pub fn enabled(&self, index: usize) -> bool {
        match ACTIONS.get(index) {
            Some(GlassMenuAction::Previous) => self.can_previous,
            Some(GlassMenuAction::TogglePlayPause) => self.can_toggle,
            Some(GlassMenuAction::Next) => self.can_next,
            Some(_) => true,
            None => false,
        }
    }

    /// 第 `index` 项的标签（播放/暂停随 `playing` 切换）。
    pub fn label(&self, index: usize) -> String {
        match ACTIONS.get(index) {
            Some(GlassMenuAction::TogglePlayPause) => {
                if self.playing {
                    "暂停".into()
                } else {
                    "播放".into()
                }
            }
            Some(action) => action.label(),
            None => String::new(),
        }
    }

    /// 进度比例 0..=1（无时长时为 0）。
    pub fn progress(&self) -> f32 {
        if !self.has_duration || self.duration_ms == 0 {
            return 0.0;
        }
        (self.position_ms as f64 / self.duration_ms as f64).clamp(0.0, 1.0) as f32
    }
}

/// 菜单里的封面（与 `meowody_media::snapshot::Artwork` 同构，避免平台层依赖媒体层）。
#[derive(Debug, Clone, PartialEq)]
pub struct MenuArtwork {
    pub width: u32,
    pub height: u32,
    /// RGBA8，长度 = width * height * 4。
    pub rgba: Vec<u8>,
    pub accent: [u8; 3],
}

/// 弹出菜单并**阻塞**直到关闭（内置消息循环）。
///
/// `owner` 是宿主窗口（可为 null），`client_x/client_y` 是宿主**客户区**坐标（通常是右键
/// 触发点的客户区坐标；菜单实际以光标屏幕位置为锚点跟随鼠标）。
///
/// 返回被选中的动作；`None` = Esc / 菜单外点击 / 失焦 / 打开失败。选中动作时宿主已经
/// 通过 [`MenuHost::menu_action`] 执行过了（返回它只是为了日志与测试）。
pub fn show(host: &mut dyn MenuHost, owner: HWND, client_x: i32, client_y: i32) -> MenuOpenOutcome<GlassMenuAction> {
    let t0 = Instant::now();
    let mapped = map_client_to_screen(owner, client_x, client_y);
    if let Err(reason) = begin(host, owner, mapped, t0) {
        info!("glass_menu failed reason={reason}");
        return MenuOpenOutcome::Failed(reason);
    }
    run_message_loop(host);
    finish(host)
}

// ===========================================================================
// 几何 / 主题 / 布局（全部是 96 DPI 下的逻辑坐标；绘制层按 `scale` 换算）
// ===========================================================================

/// 菜单逻辑宽度（v2.2 §7.1：296px，右键与托盘共用）。
pub(crate) const MENU_W: f32 = 296.0;
/// 菜单逻辑高度（6+80+42+13+34×3+6=258px；v2.3.4 移除快进/后退后为 3 条操作行）。
pub(crate) const MENU_H: f32 = 258.0;
/// 托盘菜单逻辑宽度（v2.2 §7.1：296px）。
pub(crate) const TRAY_MENU_W: f32 = 296.0;
/// 托盘菜单逻辑高度（v2.2 §7.3：6+36+13+34+13+34+34+13+34+34+13+34+6=304px）。
pub(crate) const TRAY_MENU_H: f32 = 304.0;
/// 窗口左侧留白（投影）。
pub(crate) const OFF_X: f32 = 40.0;
/// 窗口上侧留白（投影）。
pub(crate) const OFF_Y: f32 = 20.0;

/// 窗口类名（进程内只注册一次）。
const CLASS_NAME: PCWSTR = w!("Meowody.GlassMenu");
/// 计时器 id（"GLM"）。
const TIMER_ID: usize = 0x0047_4C4D;

/// 配色主题（深 / 浅）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Theme {
    Dark,
    Light,
}

impl Theme {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Theme::Dark => "dark",
            Theme::Light => "light",
        }
    }
}

/// 背板效果（v2.4）：玻璃（零模糊透明 / 路线 B 透明渐变）、磨砂（系统模糊 + 浅染色）或纯色实底。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Effect {
    Glass,
    Frosted,
    Solid,
}

impl Effect {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Effect::Glass => "glass",
            Effect::Frosted => "frosted",
            Effect::Solid => "solid",
        }
    }
}

/// 逻辑坐标矩形。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct FRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// 96 DPI 逻辑坐标下的全部命中矩形 / 绘制基准（`paint.rs` 按 `scale` 映射到像素）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct Layout {
    pub scale: f32,
    pub dpi: u32,
    pub win_w: i32,
    pub win_h: i32,
    pub menu_w: i32,
    pub menu_h: i32,
    pub off_x: i32,
    pub off_y: i32,
    /// 托盘 6 个入口行（逻辑坐标；仅托盘菜单 `compute_tray` 使用）。
    pub tray_rows: [FRect; 6],
    /// 托盘 4 条分隔线（逻辑坐标；仅 `MenuKind::Tray` 使用）。
    pub tray_dividers: [FRect; 4],
    /// 封面（v2.2：46×46，圆角 9）。
    pub cover: FRect,
    /// 封面圆角半径（逻辑像素；兼容旧字段名）。
    pub cover_r_inner: f32,
    /// 封面环厚度。
    #[cfg(test)]
    pub ring_thickness: f32,
    /// 「正在播放」卡片。
    #[cfg(test)]
    pub card: FRect,
    /// 播放控制容器。
    #[cfg(test)]
    pub transport: FRect,
    /// 进度条轨道。
    pub track: FRect,
    /// 播放控制与操作行之间的一条分隔线（行本身高 1px，上下留白组成 13px 分隔块）。
    pub dividers: [FRect; 1],
    /// 播放控制三键（上一首 / 主按钮 / 下一首）。
    pub buttons: [FRect; 3],
    /// 操作三行（设置… / 隐藏媒体条 / 退出 Meowody）。
    pub rows: [FRect; 3],
    /// 6 个互不重叠的命中热区（与视觉 34px 行同矩形；按钮为 88×34）。
    pub hits: [FRect; 6],
}

impl Layout {
    /// 按显示器 DPI 计算布局（逻辑坐标固定，窗口像素尺寸随 DPI 缩放）。
    pub(crate) fn compute(dpi: u32) -> Self {
        let dpi = dpi.max(48);
        let s = dpi as f32 / 96.0;
        let menu_w = (MENU_W * s).round() as i32;
        let menu_h = (MENU_H * s).round() as i32;
        let off_x = (OFF_X * s).round() as i32;
        let off_y = (OFF_Y * s).round() as i32;
        // v2.2 §7.2：菜单 padding 6；transport padding 2 6 6；三键均分 (284-12-8)/3 = 88。
        let button = |x: f32| FRect {
            x,
            y: 88.0,
            w: 88.0,
            h: 34.0,
        };
        let buttons = [button(12.0), button(104.0), button(196.0)];
        let row = |y: f32| FRect {
            x: 6.0,
            y,
            w: 284.0,
            h: 34.0,
        };
        let rows = [row(141.0), row(175.0), row(209.0)];
        let hit_row = |y: f32| FRect {
            x: 6.0,
            y,
            w: 284.0,
            h: 34.0,
        };
        let hits = [
            buttons[0],
            buttons[1],
            buttons[2],
            hit_row(141.0),
            hit_row(175.0),
            hit_row(209.0),
        ];
        Self {
            scale: s,
            dpi,
            win_w: menu_w + off_x * 2,
            win_h: menu_h + off_y * 2,
            menu_w,
            menu_h,
            off_x,
            off_y,
            tray_rows: [FRect::default(); 6],
            tray_dividers: [FRect::default(); 4],
            cover: FRect {
                x: 14.0,
                y: 23.0,
                w: 46.0,
                h: 46.0,
            },
            cover_r_inner: 9.0,
            #[cfg(test)]
            ring_thickness: 2.0,
            #[cfg(test)]
            card: FRect {
                x: 6.0,
                y: 6.0,
                w: 284.0,
                h: 80.0,
            },
            #[cfg(test)]
            transport: FRect {
                x: 6.0,
                y: 86.0,
                w: 284.0,
                h: 42.0,
            },
            // 信息列 x70..282；轨道夹在左右时间之间的上方，时间码分居两端。
            track: FRect {
                x: 70.0,
                y: 58.0,
                w: 212.0,
                h: 3.0,
            },
            dividers: [FRect {
                x: 16.0,
                y: 134.0,
                w: 264.0,
                h: 1.0,
            }],
            buttons,
            rows,
            hits,
        }
    }

    /// 托盘菜单布局（v2.2 §7.3；头部 36、可选行 34、分隔块 13、容器 padding 6）。
    pub(crate) fn compute_tray(dpi: u32) -> Self {
        let dpi = dpi.max(48);
        let s = dpi as f32 / 96.0;
        let menu_w = (TRAY_MENU_W * s).round() as i32;
        let menu_h = (TRAY_MENU_H * s).round() as i32;
        let off_x = (OFF_X * s).round() as i32;
        let off_y = (OFF_Y * s).round() as i32;
        let row = |y: f32| FRect {
            x: 6.0,
            y,
            w: 284.0,
            h: 34.0,
        };
        let div = |y: f32| FRect {
            x: 16.0,
            y,
            w: 264.0,
            h: 1.0,
        };
        Self {
            scale: s,
            dpi,
            win_w: menu_w + off_x * 2,
            win_h: menu_h + off_y * 2,
            menu_w,
            menu_h,
            off_x,
            off_y,
            tray_rows: [row(55.0), row(102.0), row(136.0), row(183.0), row(217.0), row(264.0)],
            tray_dividers: [div(48.0), div(95.0), div(176.0), div(257.0)],
            cover: FRect::default(),
            cover_r_inner: 0.0,
            #[cfg(test)]
            ring_thickness: 0.0,
            #[cfg(test)]
            card: FRect::default(),
            #[cfg(test)]
            transport: FRect::default(),
            track: FRect::default(),
            dividers: [FRect::default(); 1],
            buttons: [FRect::default(); 3],
            rows: [FRect::default(); 3],
            hits: [row(55.0), row(102.0), row(136.0), row(183.0), row(217.0), row(264.0)],
        }
    }
}

/// v2.1 §4.6：最近一次改变高亮的输入来源；`active_row` 唯一由它决定。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ActiveInput {
    Mouse,
    Keyboard,
}

/// 菜单打开期间的可变绘制状态（`paint.rs` 读它）。
pub(crate) struct MenuSession {
    pub layout: Layout,
    pub theme: Theme,
    /// 静态底图（预乘 BGRA）：投影、面板、卡片、播放控制容器、分隔线、封面环、主按钮。
    pub base: Vec<u32>,
    pub model: MenuModel,
    pub text_cache: paint::TextCache,
    pub hover: Option<usize>,
    pub pressed: Option<usize>,
    pub focus: Option<usize>,
    pub focus_visible: bool,
    pub last_input: ActiveInput,
}

impl MenuSession {
    /// v2.1 §4.6：全菜单唯一高亮来源（鼠标看 hover，键盘看 focus）。
    pub(crate) fn active_row(&self) -> Option<usize> {
        if self.last_input == ActiveInput::Mouse {
            self.hover
        } else {
            self.focus
        }
    }

    /// 焦点环只在键盘最后一次输入且显式移动过焦点时绘制。
    pub(crate) fn ring_visible(&self) -> bool {
        self.focus_visible && self.last_input == ActiveInput::Keyboard
    }
}

// ===========================================================================
// 命中测试 / 放置
// ===========================================================================

/// 屏幕坐标 → 菜单项下标（0..3 播放控制，3..6 操作行；None = 不在任何项上）。
///
/// v2.1 §4.3：6 个 44px 热区两两不相交，纯半开区间包含判断（不再外扩猜距离）。
fn hit_item(layout: &Layout, win_x: i32, win_y: i32, sx: i32, sy: i32) -> Option<usize> {
    let lx = (sx - win_x) as f32 / layout.scale - OFF_X;
    let ly = (sy - win_y) as f32 / layout.scale - OFF_Y;
    if !(0.0..MENU_W).contains(&lx) || !(0.0..MENU_H).contains(&ly) {
        return None;
    }
    layout
        .hits
        .iter()
        .position(|r| lx >= r.x && lx < r.x + r.w && ly >= r.y && ly < r.y + r.h)
}

fn map_client_to_screen(owner: HWND, client_x: i32, client_y: i32) -> POINT {
    let mut pt = POINT {
        x: client_x,
        y: client_y,
    };
    unsafe {
        if !owner.0.is_null() {
            let _ = ClientToScreen(owner, &mut pt);
        }
    }
    pt
}

/// 相对鼠标 8px 放在右下；右边放不下向左翻，下面放不下向上翻；最后夹进工作区。
///
/// v2.1 §4.7：光标在工作区外（左/右/上/下任务栏）时优先与工作区边缘保持 `gap` 间距，
/// 避免左竖排任务栏上菜单贴死任务栏右缘（原 0px 缝隙）。
fn place_menu(anchor: POINT, layout: &Layout, work: &RECT, gap: i32) -> (i32, i32) {
    let mut x = if anchor.x < work.left {
        work.left + gap
    } else if anchor.x >= work.right {
        work.right - gap - layout.menu_w
    } else {
        let mut x = anchor.x + gap;
        if x + layout.menu_w > work.right {
            x = anchor.x - gap - layout.menu_w;
        }
        x
    };
    let max_x = (work.right - layout.menu_w).max(work.left);
    x = x.clamp(work.left, max_x);

    let mut y = if anchor.y < work.top {
        work.top + gap
    } else if anchor.y >= work.bottom {
        work.bottom - gap - layout.menu_h
    } else {
        let mut y = anchor.y + gap;
        if y + layout.menu_h > work.bottom {
            y = anchor.y - gap - layout.menu_h;
        }
        y
    };
    let max_y = (work.bottom - layout.menu_h).max(work.top);
    y = y.clamp(work.top, max_y);
    (x, y)
}

// ===========================================================================
// 会话状态
// ===========================================================================

struct Session {
    hwnd: HWND,
    ui: MenuSession,
    effect: Effect,
    /// v2.4：兄弟底板窗（仅 Glass / Frosted 档存在；Solid 档为 None）。
    backdrop: Option<MenuBackdrop>,
    /// 当前帧（未做整体透明度 / 位移前的完整画面）。
    frame: Vec<u32>,
    done: Option<CloseReason>,
    closing: Option<Closing>,
    /// v2.1 U6：打开/绘制过程中失败原因（非 None 时 finish 返回 Failed）。
    failed: Option<&'static str>,
    fg_initial: HWND,
    t0: Instant,
    open_at: Instant,
    opened_done: bool,
    tier: meowody_core::appearance::MotionTier,
    reduced: bool,
    /// v2.1 Instant 档。
    instant: bool,
    /// 选中动作已即时投递给宿主（避免收尾重复执行）。
    action_dispatched: bool,
    /// v2.1 U5：当前 WM_TIMER 周期（16ms 动画期 / 50ms 稳定期）。
    timer_ms: u32,
    /// v2.1 §4.6：长按 latch（收到 keyup 才复位）。
    space_latched: bool,
    left_latched: bool,
    right_latched: bool,
    /// 最近一次被接受的鼠标移动坐标（用于 4 Epx 阈值）。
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
    poll_keys: [bool; 9],
    poll_pos: POINT,
    last_poll: Instant,
}

// 说明：Session 内的 HWND/HHOOK 等裸指针只在打开菜单的 UI 线程上读写（钩子回调仅读
// 两个原子量并 PostMessage），跨线程只通过本 Mutex 传递所有权，因此手动标 Send。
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

/// 右键菜单独占的全局运行时（窗口类 / 会话 / 输入队列 / 钩子与托盘菜单互不共享）。
static RUNTIME: MenuRuntime<Session> = MenuRuntime::new();

// ===========================================================================
// 动效工具
// ===========================================================================

/// 当前帧的整体不透明度（0..=1）。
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

/// 当前帧的整体位移（物理像素；向下为正）。关闭从采样 offset 单调收敛到 0。
fn current_offset_px(s: &Session, now: Instant) -> i32 {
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
        OPEN_RISE,
    )
}

/// 把 `s.frame` 按当前动效状态呈现（整体透明度 + 打开时上浮 2px 位移）。
///
/// v2.1 §4.5：中途 present 失败先降级 `Effect::Solid` 重绘一次；仍失败记录 `failed="present"`，
/// 收尾后宿主回退原生菜单。
fn present_current(s: &mut Session, alpha: f32) -> bool {
    if s.hwnd.0.is_null() {
        // 无头单测没有真实分层窗口：视为呈现成功，不触发 Solid 降级/失败回退。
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
        s.ui.base = paint::build_base(&s.ui.layout, s.ui.theme, Effect::Solid);
        s.frame = paint::render_frame(&mut s.ui);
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

/// 重画一帧并立即呈现（悬停 / 焦点 / 模型变化时调用）。
fn render_and_present(s: &mut Session) {
    s.frame = paint::render_frame(&mut s.ui);
    let alpha = current_alpha(s, Instant::now());
    present_current(s, alpha);
}

fn set_model(s: &mut Session, model: MenuModel) {
    if s.ui.model == model {
        return;
    }
    s.ui.model = model;
    // 焦点 / 按下项可能因为播放状态变化而变成禁用项。
    if let Some(f) = s.ui.focus
        && !s.ui.model.enabled(f)
    {
        s.ui.focus = None;
    }
    if let Some(p) = s.ui.pressed
        && !s.ui.model.enabled(p)
    {
        s.ui.pressed = None;
    }
    render_and_present(s);
}

/// ↑/↓ 在可操作项之间移动（跳过禁用项；首尾循环）。
fn move_focus(model: &MenuModel, focus: Option<usize>, dir: i32) -> Option<usize> {
    let enabled: Vec<usize> = (0..ACTIONS.len()).filter(|i| model.enabled(*i)).collect();
    if enabled.is_empty() {
        return None;
    }
    let step = if dir >= 0 { 1i32 } else { -1i32 };
    match focus.and_then(|f| enabled.iter().position(|i| *i == f)) {
        Some(pos) => {
            let n = enabled.len() as i32;
            Some(enabled[(pos as i32 + step).rem_euclid(n) as usize])
        }
        None => Some(if step > 0 {
            enabled[0]
        } else {
            *enabled.last().unwrap_or(&enabled[0])
        }),
    }
}

// ===========================================================================
// 事件处理
// ===========================================================================

fn request_close(s: &mut Session, reason: CloseReason) {
    if s.closing.is_some() || s.done.is_some() {
        return;
    }
    // v2.1 U1：关闭首帧必须等于采样时实际 alpha / offset（同一 now）。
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
    if !s.ui.model.enabled(i) {
        return;
    }
    s.ui.pressed = None;
    s.ui.focus = Some(i);
    let now = Instant::now();
    let from_alpha = current_alpha(s, now);
    let from_offset_px = current_offset_px(s, now);
    // v2.1：选中即标记 done（step 里立刻投递动作，不等尾帧）；关闭动画仍从采样值收敛。
    s.done = Some(CloseReason::Item(i));
    if !s.instant {
        s.closing = Some(Closing {
            select: Some(i),
            started: now,
            from_alpha,
            from_offset_px,
        });
    }
}

/// v2.1：关闭期释放全局输入钩子（不再抢输入；计时器保留驱动尾帧）。
fn release_input_hooks(s: &mut Session) {
    release_hooks::<Session>(&mut s.mouse_hook, &mut s.keyboard_hook, &mut s.using_hook);
}

fn process_key(s: &mut Session, vk: u32, inline: &mut Vec<GlassMenuAction>) {
    if s.closing.is_some() || s.done.is_some() {
        return;
    }
    match vk {
        KEY_ESCAPE => request_close(s, CloseReason::Escape),
        KEY_UP | KEY_DOWN | KEY_TAB | KEY_TAB_BACK | KEY_HOME | KEY_END => {
            let next = match vk {
                KEY_UP | KEY_TAB_BACK => move_focus(&s.ui.model, s.ui.focus, -1),
                KEY_DOWN | KEY_TAB => move_focus(&s.ui.model, s.ui.focus, 1),
                KEY_HOME => first_enabled(&s.ui.model),
                KEY_END => last_enabled(&s.ui.model),
                _ => unreachable!(),
            };
            s.ui.focus = next;
            s.ui.hover = None;
            s.ui.last_input = ActiveInput::Keyboard;
            s.ui.focus_visible = true;
            render_and_present(s);
        }
        KEY_LEFT => {
            if !s.left_latched && s.ui.model.enabled(0) {
                s.left_latched = true;
                inline.push(GlassMenuAction::Previous);
            }
        }
        KEY_RIGHT => {
            if !s.right_latched && s.ui.model.enabled(2) {
                s.right_latched = true;
                inline.push(GlassMenuAction::Next);
            }
        }
        KEY_SPACE | KEY_RETURN => {
            if vk == KEY_SPACE {
                if s.space_latched {
                    return;
                }
                s.space_latched = true;
            }
            let target = match s.ui.focus {
                Some(f) if s.ui.model.enabled(f) => Some(f),
                _ => {
                    // focus=None：右键默认主按钮「暂停/播放」，其次首个可用项。
                    if s.ui.focus.is_none() {
                        if s.ui.model.enabled(1) {
                            Some(1)
                        } else {
                            first_enabled(&s.ui.model)
                        }
                    } else {
                        None
                    }
                }
            };
            if let Some(f) = target {
                s.ui.last_input = ActiveInput::Keyboard;
                s.ui.hover = None;
                s.ui.focus_visible = true;
                select_item(s, f);
            }
        }
        _ => {}
    }
}

fn first_enabled(model: &MenuModel) -> Option<usize> {
    (0..ACTIONS.len()).find(|i| model.enabled(*i))
}

fn last_enabled(model: &MenuModel) -> Option<usize> {
    (0..ACTIONS.len()).rev().find(|i| model.enabled(*i))
}

fn process_event(s: &mut Session, ev: InputEvent, inline: &mut Vec<GlassMenuAction>) {
    if let InputKind::KeyUp(vk) = ev.kind {
        match vk {
            KEY_SPACE => s.space_latched = false,
            KEY_LEFT => s.left_latched = false,
            KEY_RIGHT => s.right_latched = false,
            _ => {}
        }
        return;
    }
    match ev.kind {
        InputKind::Key(vk) => {
            process_key(s, vk, inline);
            return;
        }
        InputKind::KeyBackTab => {
            process_key(s, KEY_TAB_BACK, inline);
            return;
        }
        _ => {}
    }
    if s.closing.is_some() || s.done.is_some() {
        return;
    }
    let inside_menu = pt_in_rect(&s.menu_screen, ev.x, ev.y);
    let item = if inside_menu {
        hit_item(&s.ui.layout, s.win_x, s.win_y, ev.x, ev.y)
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
                let had_ring = s.ui.focus_visible;
                s.ui.focus_visible = false;
                if let Some(i) = item {
                    if s.ui.model.enabled(i) {
                        s.ui.pressed = Some(i);
                        s.ui.hover = Some(i);
                        s.ui.focus = Some(i);
                        render_and_present(s);
                    } else {
                        s.ui.pressed = None;
                        if had_ring {
                            render_and_present(s);
                        }
                    }
                } else {
                    s.ui.pressed = None;
                    if had_ring {
                        render_and_present(s);
                    }
                }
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

/// 轮询兜底用到的「菜单按键」：方向键 / 回车 / 空格。
const POLL_KEYS: [(VIRTUAL_KEY, u32); 9] = [
    (VIRTUAL_KEY(0x26), KEY_UP),
    (VIRTUAL_KEY(0x28), KEY_DOWN),
    (VIRTUAL_KEY(0x25), KEY_LEFT),
    (VIRTUAL_KEY(0x27), KEY_RIGHT),
    (VIRTUAL_KEY(0x0D), KEY_RETURN),
    (VIRTUAL_KEY(0x20), KEY_SPACE),
    (VIRTUAL_KEY(0x24), KEY_HOME),
    (VIRTUAL_KEY(0x23), KEY_END),
    (VIRTUAL_KEY(0x09), KEY_TAB),
];

fn alt_down() -> bool {
    unsafe { (GetAsyncKeyState(0x12) as u16 & 0x8000) != 0 }
}

/// 钩子安装失败时的兜底：用 `GetAsyncKeyState` 轮询按键沿 + 光标位置。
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
    if now[0] != prev[0] {
        events.push(InputEvent {
            kind: if now[0] { InputKind::LDown } else { InputKind::LUp },
            x,
            y,
        });
    }
    if now[1] != prev[1] {
        events.push(InputEvent {
            kind: if now[1] { InputKind::RDown } else { InputKind::RUp },
            x,
            y,
        });
    }
    if now[2] != prev[2] {
        events.push(InputEvent {
            kind: if now[2] { InputKind::MDown } else { InputKind::MUp },
            x,
            y,
        });
    }
    let esc_down = unsafe { key_down(VK_ESCAPE) };
    if esc_down && !s.poll_esc {
        events.push(InputEvent {
            kind: InputKind::Key(KEY_ESCAPE),
            x: 0,
            y: 0,
        });
    }
    s.poll_esc = esc_down;
    let alt = alt_down();
    let shift = unsafe { key_down(VK_SHIFT) };
    for (i, (vk, code)) in POLL_KEYS.iter().enumerate() {
        let mut down = unsafe { key_down(*vk) };
        if alt && matches!(*code, KEY_SPACE | KEY_RETURN | KEY_LEFT | KEY_RIGHT) {
            down = false;
        }
        let code = if *vk == VIRTUAL_KEY(0x09) && shift {
            KEY_TAB_BACK
        } else {
            *code
        };
        if down && !s.poll_keys[i] {
            events.push(InputEvent {
                kind: InputKind::Key(code),
                x: 0,
                y: 0,
            });
        } else if !down && s.poll_keys[i] && matches!(code, KEY_SPACE | KEY_LEFT | KEY_RIGHT) {
            events.push(InputEvent {
                kind: InputKind::KeyUp(code),
                x: 0,
                y: 0,
            });
        }
        s.poll_keys[i] = down;
    }
}

/// 一步：处理事件队列 → 交给宿主执行即时动作 / 轮询模型 → 推进动效 → 返回是否继续。
fn step(host: &mut dyn MenuHost) -> bool {
    let tick = RUNTIME.tick_pending.swap(false, Ordering::SeqCst);
    let mut events = RUNTIME.drain_queue();
    let mut inline: Vec<GlassMenuAction> = Vec::new();

    // 1) 事件 + 兜底轮询 + 失焦检测（持锁）。
    // 源扫描回归测试按单行断言 alive/pumpable 元组（P1-15），因此禁止 rustfmt 折行。
    #[rustfmt::skip]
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
            process_event(s, ev, &mut inline);
        }
        (s.done.is_none() && s.closing.is_none(), s.done.is_none() || s.closing.is_some())
    };
    // v2.1 U5：动画期 16ms / 稳定期 50ms；周期变化在 SESSION 锁外重设 SetTimer。
    sync_timer_period();

    // 2) v2.1 U1：选中动作立即投递 + 关闭期释放输入钩子（不等 100ms 尾帧）。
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
                Some(ACTIONS[i.min(ACTIONS.len() - 1)])
            } else {
                None
            }
        } else {
            None
        }
    };
    if let Some(a) = pending_action {
        host.menu_action(a);
    }

    // 2) 菜单内即时动作（← / → / Space）：菜单保持打开，交给宿主执行后刷新模型。
    if alive && !inline.is_empty() {
        for a in &inline {
            host.menu_action(*a);
        }
        host.menu_tick();
        let model = host.menu_model();
        let mut g = match RUNTIME.session.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        if let Some(s) = g.as_mut() {
            s.last_poll = Instant::now();
            set_model(s, model);
        }
    } else if alive && tick {
        // 3) 50 ms 节拍轮询媒体状态（切歌 / 播放态 / 进度 / 封面）。
        let due = match RUNTIME.session.lock() {
            Ok(g) => g.as_ref().is_some_and(|s| s.last_poll.elapsed() >= POLL_INTERVAL),
            Err(_) => false,
        };
        if due {
            host.menu_tick();
            let model = host.menu_model();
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
    // 3b) 宿主保活：菜单的阻塞消息循环占着主线程，宿主主循环停摆；每个节拍给宿主一次
    //     跑自己「保活」工作的机会（媒体条继续渲染 / 轮询），不持菜单锁、不持 SESSION 锁。
    //     P1-15：`pumpable` 单独记账——关闭淡出期间也要保活（模块文档承诺每 ~16 ms
    //     调用一次 menu_pump），原先 `alive` 把淡出的 ≤220 ms 也挡住了，媒体条整个冻结。
    if pumpable {
        host.menu_pump();
    }

    // 4) 动效推进 / 收尾判定（持锁）。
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
                if let Some(i) = c.select {
                    s.done = Some(CloseReason::Item(i));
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

// ===========================================================================
// 钩子 / 窗口过程
// ===========================================================================

unsafe extern "system" fn glass_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { crate::menu_common::menu_wndproc::<Session>(hwnd, msg, wparam, lparam) }
}
// ===========================================================================
// 打开 / 消息循环 / 收尾
// ===========================================================================

fn begin(host: &mut dyn MenuHost, owner: HWND, mapped: POINT, t0: Instant) -> Result<(), &'static str> {
    unsafe { begin_inner(host, owner, mapped, t0) }
}

unsafe fn begin_inner(host: &mut dyn MenuHost, owner: HWND, mapped: POINT, t0: Instant) -> Result<(), &'static str> {
    unsafe {
        if RUNTIME.is_busy() {
            return Err("session_lock");
        }
        if injected_failure("create_window") {
            info!("glass_menu error=create_window injected=true");
            return Err("create_window");
        }

        // 1) 锚点：鼠标屏幕位置（GetCursorPos）；失败则退回客户区坐标映射结果。
        let mut cur = POINT::default();
        let anchor = if GetCursorPos(&mut cur).is_ok() { cur } else { mapped };

        // 2) 所在显示器的工作区 + DPI（Per-Monitor V2 下按显示器取值）。
        let (work, dpi) = monitor_work_area_and_dpi(anchor);

        let layout = Layout::compute(dpi);
        let gap = (CURSOR_GAP * layout.scale).round() as i32;
        let (menu_x, menu_y) = place_menu(anchor, &layout, &work, gap);
        let win_x = menu_x - layout.off_x;
        let win_y = menu_y - layout.off_y;

        // 3) 主题 / 动效 / 效果决策 / 初始模型（都来自宿主）。
        let theme = if host.menu_is_dark() { Theme::Dark } else { Theme::Light };
        let tier = host.menu_motion_tier();
        let reduced = tier != meowody_core::appearance::MotionTier::Full;
        let instant = tier == meowody_core::appearance::MotionTier::Instant;
        let model = host.menu_model();
        let requested_mode = host.menu_backdrop_mode();
        let dy0 = initial_offset_px(reduced, layout.scale, OPEN_RISE);

        // v2.4：按「系统条件 + 用户档位」决策；玻璃 / 磨砂档在菜单窗正后方建兄弟底板窗。
        // 路线 A → B 都失败时降级实底并记 fallback reason=backdrop-window（不静默）。
        let (mut effect, mut fallback_reason) = resolve_effect(env_flag("MEOWODY_GLASS_FORCE_SOLID"), requested_mode);
        let mut backdrop: Option<MenuBackdrop> = None;
        if effect != Effect::Solid {
            let (bx, by, _, _) = panel_screen_rect(win_x, win_y, &layout, dy0);
            match create_menu_backdrop(
                bx,
                by,
                &layout,
                requested_mode,
                theme == Theme::Dark,
                "glass_menu",
                "MEOWODY_GLASS",
            ) {
                Ok(b) => backdrop = Some(b),
                Err(_) => {
                    effect = Effect::Solid;
                    fallback_reason = Some("backdrop-window");
                }
            }
        }
        let base = paint::build_base(&layout, theme, effect);
        if let Some(reason) = fallback_reason {
            info!("glass_menu fallback reason={reason}");
        }

        // 初始 hover：通常光标在菜单外（gap 8px）；仅当夹紧后菜单盖住了光标才会命中。
        let initial_hover = hit_item(&layout, win_x, win_y, anchor.x, anchor.y);
        let ui = MenuSession {
            layout,
            theme,
            base,
            model,
            text_cache: paint::TextCache::new(),
            hover: initial_hover,
            pressed: None,
            focus: None,
            focus_visible: false,
            last_input: ActiveInput::Mouse,
        };

        // 4) 注册窗口类（进程内只注册一次）并创建分层弹出窗口。
        let (hwnd, hinstance) =
            create_menu_window::<Session>(CLASS_NAME, glass_wndproc, owner, win_x, win_y, &layout, "glass_menu")?;

        let fg_before = GetForegroundWindow();
        let open_at = Instant::now();

        // 首帧（打开动效第 0 帧：透明或按减少动效直接全显）。
        let mut ui = ui;
        let frame = paint::render_frame(&mut ui);
        let initial_alpha = if instant { 1.0 } else { 0.0 };
        let mut first_frame = frame.clone();
        let first_present_ok = if injected_failure("first_present") {
            false
        } else {
            present_first_frame(hwnd, win_x, win_y, &layout, &mut first_frame, initial_alpha, dy0)
        };
        if !first_present_ok {
            let _ = DestroyWindow(hwnd);
            drop(backdrop);
            info!("glass_menu error=present");
            return Err("first_present");
        }
        // 底板窗先显、菜单窗后显：后者以 HWND_TOPMOST 置顶，正好压在底板窗上方。
        if let Some(b) = backdrop.as_ref() {
            b.show();
        }
        show_no_activate(hwnd);
        let open_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let fg_after = GetForegroundWindow();

        // 5) 低级钩子（全局鼠标 + 键盘）。任一个失败则全部退回轮询。
        let (mut mouse_hook, mut keyboard_hook, using_hook) = install_input_hooks::<Session>(hinstance, hwnd);
        let timer_ms = menu_tick_ms(tier, instant, false, crate::wait::FrameClock::new(hwnd).refresh_hz());
        let timer = start_timer_or_cleanup::<Session>(
            hwnd,
            timer_ms,
            TIMER_ID,
            &mut mouse_hook,
            &mut keyboard_hook,
            "glass_menu",
            &mut backdrop,
        )?;

        let menu_screen = RECT {
            left: menu_x,
            top: menu_y,
            right: menu_x + layout.menu_w,
            bottom: menu_y + layout.menu_h,
        };
        let dims = (layout.win_w, layout.win_h, layout.menu_w, layout.menu_h);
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
            left_latched: false,
            right_latched: false,
            last_mouse: anchor,
            win_x,
            win_y,
            menu_screen,
            mouse_hook,
            keyboard_hook,
            timer,
            using_hook,
            poll_prev: [false; 3],
            poll_esc: false,
            poll_keys: [false; 9],
            poll_pos: anchor,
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
            "glass_menu show theme={} effect={} open_ms={:.1} size={}x{} menu={}x{} at={},{} anchor={},{} dpi={} input={} reduced={} fg_before={:#x} fg_after={:#x}",
            theme.name(),
            effect.name(),
            open_ms,
            dims.0,
            dims.1,
            dims.2,
            dims.3,
            menu_x,
            menu_y,
            anchor.x,
            anchor.y,
            layout.dpi,
            if using_hook { "hook" } else { "poll" },
            reduced,
            fg_before.0 as usize,
            fg_after.0 as usize,
        );
        info!(
            "glass_menu open theme={} effect={} open_ms={:.1}",
            theme.name(),
            effect.name(),
            open_ms
        );
        Ok(())
    }
}

fn run_message_loop(host: &mut dyn MenuHost) {
    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        // M-10：`GetMessageW` 返回 0 = 收到 `WM_QUIT`。菜单打开期间用户从托盘
        // 菜单 / 热键发出的退出请求不能被吞掉——重投给宿主主循环后再退出本循环
        // （与 `web_settings.rs` 的既有惯例一致）。`< 0` 是错误，直接退出。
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

/// 收尾：摘钩子/定时器/窗口，写关闭日志；返回 Chosen / Cancelled / Failed。
fn finish(host: &mut dyn MenuHost) -> MenuOpenOutcome<GlassMenuAction> {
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
        info!("glass_menu failed reason={reason} ms={ms:.0}");
        return MenuOpenOutcome::Failed(reason);
    }
    match done {
        CloseReason::Item(i) => {
            let action = ACTIONS[i.min(ACTIONS.len() - 1)];
            info!(
                "glass_menu select action={} ms={:.0} fg={} effect={}",
                action_key(action),
                ms,
                fg_state,
                sess.effect.name()
            );
            info!(
                "glass_menu close reason=item action={} ms={:.0} fg={}",
                action_key(action),
                ms,
                fg_state
            );
            // v2.1：动作通常已在选中瞬间投递；若因异常路径未投递则在收尾兜底一次。
            if !sess.action_dispatched {
                host.menu_action(action);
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
                "glass_menu dismiss reason={} ms={:.0} fg={} fg0={:#x} fg_now={:#x}",
                reason, ms, fg_state, sess.fg_initial.0 as usize, fg_now.0 as usize
            );
            info!("glass_menu close reason={} ms={:.0} fg={}", reason, ms, fg_state);
            MenuOpenOutcome::Cancelled
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// M-10 回归：模态菜单循环收到 `WM_QUIT`（`GetMessageW` 返回 0）必须
    /// `PostQuitMessage` 重投给宿主主循环，而不是直接 break 吞掉。
    #[test]
    fn message_loop_reposts_wm_quit() {
        let src = include_str!("glass_menu.rs");
        let start = src
            .find("fn run_message_loop(host: &mut dyn MenuHost)")
            .expect("run_message_loop 定义");
        let tail = &src[start..];
        let end = tail.find("\nfn ").unwrap_or(tail.len());
        let body = &tail[..end];
        assert!(
            body.contains("PostQuitMessage(msg.wParam.0 as i32)"),
            "WM_QUIT 必须重投（M-10）"
        );
        let repost = body
            .find("if ret.0 == 0")
            .expect("必须显式区分 ret.0 == 0（WM_QUIT）与 < 0（错误）");
        let post = body.find("PostQuitMessage").expect("PostQuitMessage");
        assert!(repost < post, "重投必须发生在 ret.0 == 0 分支内");
    }

    /// P1-15 回归：关闭淡出期间（`done` 已设、`closing` 仍为 Some）也必须保活——
    /// `pumpable` 必须同时看 `done` 与 `closing`。
    #[test]
    fn menu_pump_keeps_running_during_close_fade() {
        let src = include_str!("glass_menu.rs");
        let start = src.find("fn step(host: &mut dyn MenuHost)").expect("step 定义");
        let tail = &src[start..];
        let end = tail.find("\nfn ").unwrap_or(tail.len());
        let body = &tail[..end];
        let pump_guard = body
            .rfind("if pumpable {")
            .expect("menu_pump 必须由 pumpable 守卫（P1-15）");
        let pump = body[pump_guard..].find("host.menu_pump()").expect("menu_pump 调用");
        assert!(pump > 0, "pumpable 守卫必须紧挨 menu_pump");
        // alive 元组里必须带上 pumpable（= done.is_none() || closing.is_some()）。
        assert!(
            body.contains("(s.done.is_none() && s.closing.is_none(), s.done.is_none() || s.closing.is_some())"),
            "step 的存活判定必须拆出 pumpable（P1-15）"
        );
    }

    /// P1-15 回归：选中动作已定（`CloseReason::Item`）时，present 失败不得判
    /// Failed（宿主会弹原生回退菜单造成动作双执行）。
    #[test]
    fn finish_prefers_done_over_failed_after_selection() {
        let src = include_str!("glass_menu.rs");
        let start = src.find("fn finish(host: &mut dyn MenuHost)").expect("finish 定义");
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

    fn model_all_enabled() -> MenuModel {
        MenuModel {
            has_session: true,
            playing: true,
            title: "夜航".into(),
            artist: "青屿".into(),
            position_ms: 138_000,
            duration_ms: 272_400,
            has_duration: true,
            can_previous: true,
            can_toggle: true,
            can_next: true,
            artwork: None,
            hotkeys_enabled: false,
        }
    }

    #[test]
    fn action_labels_and_order() {
        assert_eq!(ACTIONS.len(), 6);
        assert_eq!(ACTIONS[0], GlassMenuAction::Previous);
        assert_eq!(ACTIONS[1], GlassMenuAction::TogglePlayPause);
        assert_eq!(ACTIONS[2], GlassMenuAction::Next);
        assert_eq!(ACTIONS[3], GlassMenuAction::OpenSettings);
        assert_eq!(ACTIONS[4], GlassMenuAction::HideMediaBar);
        assert_eq!(ACTIONS[5], GlassMenuAction::Quit);
        assert_eq!(GlassMenuAction::Previous.label(), "上一首");
        assert_eq!(GlassMenuAction::OpenSettings.label(), "设置…");
        assert_eq!(GlassMenuAction::HideMediaBar.label(), "隐藏媒体条");
        assert_eq!(GlassMenuAction::Quit.label(), "退出 Meowody");
        assert!(
            !format!("{ACTIONS:?}").contains("Seek"),
            "右键菜单不得再有快进/后退动作"
        );
    }

    #[test]
    fn model_labels_follow_playing_state() {
        let mut m = model_all_enabled();
        assert_eq!(m.label(0), "上一首");
        assert_eq!(m.label(1), "暂停");
        assert_eq!(m.label(2), "下一首");
        assert_eq!(m.label(3), "设置…");
        assert_eq!(m.label(4), "隐藏媒体条");
        assert_eq!(m.label(5), "退出 Meowody");
        assert_eq!(m.label(6), "");
        m.playing = false;
        assert_eq!(m.label(1), "播放");
    }

    #[test]
    fn model_enabled_maps_capabilities() {
        let mut m = model_all_enabled();
        for i in 0..6 {
            assert!(m.enabled(i), "item {i}");
        }
        m.can_previous = false;
        m.can_toggle = false;
        m.can_next = false;
        assert!(!m.enabled(0));
        assert!(!m.enabled(1));
        assert!(!m.enabled(2));
        // 操作行不依赖媒体能力。
        assert!(m.enabled(3) && m.enabled(4) && m.enabled(5));
        assert!(!m.enabled(6));
        assert!(!m.enabled(99));
    }

    #[test]
    fn model_progress_clamps() {
        let mut m = model_all_enabled();
        assert!((m.progress() - 0.5066).abs() < 0.001, "{}", m.progress());
        m.position_ms = 999_999;
        assert_eq!(m.progress(), 1.0);
        m.has_duration = false;
        assert_eq!(m.progress(), 0.0);
        m.has_duration = true;
        m.duration_ms = 0;
        assert_eq!(m.progress(), 0.0);
    }

    #[test]
    fn layout_at_96dpi_matches_v22_right_menu_geometry() {
        let l = Layout::compute(96);
        assert_eq!((l.menu_w, l.menu_h), (296, 258));
        assert_eq!((l.win_w, l.win_h), (376, 298));
        assert_eq!((l.off_x, l.off_y), (40, 20));
        assert_eq!(l.scale, 1.0);
        // v2.2 §7.2/7.3：封面 46、圆角 9；曲目块和 transport 仍保留基准矩形供绘制/测试。
        assert_eq!(
            l.cover,
            FRect {
                x: 14.0,
                y: 23.0,
                w: 46.0,
                h: 46.0
            }
        );
        assert_eq!(l.cover_r_inner, 9.0);
        assert_eq!(
            l.card,
            FRect {
                x: 6.0,
                y: 6.0,
                w: 284.0,
                h: 80.0
            }
        );
        assert_eq!(
            l.transport,
            FRect {
                x: 6.0,
                y: 86.0,
                w: 284.0,
                h: 42.0
            }
        );
        assert_eq!(
            l.track,
            FRect {
                x: 70.0,
                y: 58.0,
                w: 212.0,
                h: 3.0
            }
        );
        assert_eq!(
            l.dividers,
            [FRect {
                x: 16.0,
                y: 134.0,
                w: 264.0,
                h: 1.0
            }]
        );
        // 三键各 88×34、y88，4px 间隙；操作行 284×34。
        for (i, x) in [12.0f32, 104.0, 196.0].into_iter().enumerate() {
            assert_eq!(
                l.buttons[i],
                FRect {
                    x,
                    y: 88.0,
                    w: 88.0,
                    h: 34.0
                },
                "button {i}"
            );
            assert_eq!(l.hits[i], l.buttons[i], "hit {i} 必须等于视觉按钮");
        }
        assert_eq!(l.buttons[1].x - (l.buttons[0].x + l.buttons[0].w), 4.0);
        assert_eq!(l.buttons[2].x - (l.buttons[1].x + l.buttons[1].w), 4.0);
        for (i, y) in [141.0f32, 175.0, 209.0].into_iter().enumerate() {
            assert_eq!(
                l.rows[i],
                FRect {
                    x: 6.0,
                    y,
                    w: 284.0,
                    h: 34.0
                },
                "row {i}"
            );
            assert_eq!(l.hits[3 + i], l.rows[i], "hit {} 必须等于视觉行", 3 + i);
        }
        assert_eq!(MENU_H - (l.rows[2].y + l.rows[2].h), 15.0);
        // 6 个 34px 热区两两不相交；分隔线在两组之间且不命中。
        for i in 0..6 {
            assert_eq!(l.hits[i].h, 34.0);
            for j in i + 1..6 {
                let (a, b) = (l.hits[i], l.hits[j]);
                assert!(
                    !(a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h),
                    "hits {i}/{j}"
                );
            }
        }
        // 托盘：304 总高、6 行 34 高，4 条分隔线；头部 36 + 可选行 34。
        let t = Layout::compute_tray(96);
        assert_eq!((t.menu_w, t.menu_h), (296, 304));
        assert_eq!(
            t.tray_rows,
            [
                FRect {
                    x: 6.0,
                    y: 55.0,
                    w: 284.0,
                    h: 34.0
                },
                FRect {
                    x: 6.0,
                    y: 102.0,
                    w: 284.0,
                    h: 34.0
                },
                FRect {
                    x: 6.0,
                    y: 136.0,
                    w: 284.0,
                    h: 34.0
                },
                FRect {
                    x: 6.0,
                    y: 183.0,
                    w: 284.0,
                    h: 34.0
                },
                FRect {
                    x: 6.0,
                    y: 217.0,
                    w: 284.0,
                    h: 34.0
                },
                FRect {
                    x: 6.0,
                    y: 264.0,
                    w: 284.0,
                    h: 34.0
                },
            ]
        );
        assert_eq!(
            t.tray_dividers,
            [
                FRect {
                    x: 16.0,
                    y: 48.0,
                    w: 264.0,
                    h: 1.0
                },
                FRect {
                    x: 16.0,
                    y: 95.0,
                    w: 264.0,
                    h: 1.0
                },
                FRect {
                    x: 16.0,
                    y: 176.0,
                    w: 264.0,
                    h: 1.0
                },
                FRect {
                    x: 16.0,
                    y: 257.0,
                    w: 264.0,
                    h: 1.0
                },
            ]
        );
        assert_eq!(t.menu_h as f32 - (t.tray_rows[5].y + t.tray_rows[5].h), 6.0);
        for i in 0..6 {
            assert_eq!(t.hits[i], t.tray_rows[i]);
        }
    }

    #[test]
    fn layout_scales_with_dpi_and_keeps_logical_rects() {
        let l96 = Layout::compute(96);
        let l144 = Layout::compute(144);
        assert_eq!(l144.scale, 1.5);
        assert_eq!((l144.menu_w, l144.menu_h), (444, 387));
        assert_eq!((l144.off_x, l144.off_y), (60, 30));
        assert_eq!((l144.win_w, l144.win_h), (564, 447));
        // 交互矩形仍是逻辑坐标（绘制层负责乘 scale）。
        assert_eq!(l96.rows[0].y, l144.rows[0].y);
        assert_eq!(l96.buttons[1].w, l144.buttons[1].w);
        // 200% DPI：菜单 592×516 + 左右各 80、上下各 40。
        let l192 = Layout::compute(192);
        assert_eq!((l192.menu_w, l192.menu_h), (592, 516));
        assert_eq!((l192.win_w, l192.win_h), (752, 596));
    }

    #[test]
    fn placement_flips_and_clamps() {
        let l = Layout::compute(96);
        assert_eq!((l.menu_w, l.menu_h), (296, 258));
        let work = RECT {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1392,
        };
        // 任务栏 (300, 1416) 附近：向上弹，在工作区底部保留 8px。
        let (x, y) = place_menu(POINT { x: 300, y: 1416 }, &l, &work, 8);
        assert_eq!(x, 308);
        assert_eq!(y, 1392 - 8 - 258, "光标在底部任务栏（工作区外）→ 底缘留 8px 间距");
        // 右下角：向左上翻。
        let (x, y) = place_menu(POINT { x: 2550, y: 1380 }, &l, &work, 8);
        assert_eq!(x, 2550 - 8 - 296);
        assert_eq!(y, 1380 - 8 - 258);
        // 左上角：夹进工作区。
        let (x, y) = place_menu(POINT { x: 2, y: 2 }, &l, &work, 8);
        assert_eq!((x, y), (10, 10));
        // 多屏：副屏工作区从 (1920, 0) 起，锚点在副屏右下。
        let work2 = RECT {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1040,
        };
        let (x, y) = place_menu(POINT { x: 3830, y: 1030 }, &l, &work2, 8);
        assert_eq!(x, 3830 - 8 - 296);
        assert_eq!(y, 1030 - 8 - 258);
        assert!(x >= 1920 && x + l.menu_w <= 3840);
        assert!(y >= 0 && y + l.menu_h <= 1040);
        // 工作区比菜单还小时贴着左上角，不越界。
        let tiny = RECT {
            left: 10,
            top: 20,
            right: 200,
            bottom: 200,
        };
        let (x, y) = place_menu(POINT { x: 100, y: 100 }, &l, &tiny, 8);
        assert_eq!((x, y), (10, 20));
    }

    #[test]
    fn v21_placement_keeps_8px_from_left_taskbar_and_scales_on_secondary_dpi() {
        let l = Layout::compute(96);
        let work = RECT {
            left: 48,
            top: 0,
            right: 2560,
            bottom: 1440,
        };
        // 光标在左竖排任务栏（工作区外 x=20）→ 菜单左缘 = rcWork.left + 8。
        let (x, y) = place_menu(POINT { x: 20, y: 300 }, &l, &work, 8);
        assert_eq!(x, 56, "左任务栏菜单左缘必须留 8px（不再贴死 48）");
        assert_eq!(y, 308);
        // 右/上/下工作区外对称留 8px。
        let (x, _y) = place_menu(POINT { x: 2570, y: 700 }, &l, &work, 8);
        assert_eq!(x + l.menu_w, work.right - 8);
        let (_x, y) = place_menu(POINT { x: 300, y: -5 }, &l, &work, 8);
        assert_eq!(y, 8);
        let (_x, y) = place_menu(POINT { x: 300, y: 1460 }, &l, &work, 8);
        assert_eq!(y + l.menu_h, work.bottom - 8);
        // 副屏 150% DPI、负坐标工作区。
        let l144 = Layout::compute(144);
        let work144 = RECT {
            left: -2560,
            top: 0,
            right: 0,
            bottom: 1600,
        };
        let (x, y) = place_menu(POINT { x: -2570, y: 300 }, &l144, &work144, 12);
        assert_eq!(x, -2560 + 12);
        assert!(x >= work144.left && x + l144.menu_w <= work144.right);
        assert!(y >= 0 && y + l144.menu_h <= work144.bottom);
        let _ = x;
    }

    #[test]
    fn hit_test_covers_every_item_core() {
        let l = Layout::compute(96);
        let (wx, wy) = (100, 100);
        let lp = |lx: f32, ly: f32| {
            hit_item(
                &l,
                wx,
                wy,
                wx + (lx + OFF_X).round() as i32,
                wy + (ly + OFF_Y).round() as i32,
            )
        };
        for (i, r) in l.hits.iter().enumerate() {
            assert_eq!(lp(r.x + r.w * 0.5, r.y + r.h * 0.5), Some(i), "item {i} 中心");
            assert_eq!(lp(r.x, r.y), Some(i), "item {i} 左上含");
            assert_eq!(lp(r.x + r.w - 1.0, r.y + r.h - 1.0), Some(i), "item {i} 右下含");
        }
        // 曲目信息、按钮间隙、分隔线、菜单 padding/外缘不命中（半开区间、无外扩）。
        for (x, y) in [
            (180.0, 60.0),
            (180.0, 84.0),
            (102.0, 100.0),
            (180.0, 134.0),
            (16.0, 134.0),
            (180.0, 123.0),
            (5.0, 5.0),
            (300.0, 100.0),
        ] {
            assert_eq!(lp(x, y), None, "({x},{y}) 不应命中");
        }
    }

    #[test]
    fn v22_hits_cover_only_visual_items_without_expansion() {
        let l = Layout::compute(96);
        let (wx, wy) = (100, 100);
        let lp = |lx: f32, ly: f32| {
            hit_item(
                &l,
                wx,
                wy,
                wx + (lx + OFF_X).round() as i32,
                wy + (ly + OFF_Y).round() as i32,
            )
        };
        let b = l.buttons[0];
        assert_eq!(lp(b.x - 1.0, b.y), None, "按钮左沿外不命中");
        assert_eq!(lp(b.x, b.y - 1.0), None, "按钮上沿外不命中");
        assert_eq!(lp(b.x + b.w - 1.0, b.y + b.h - 1.0), Some(0));
        assert_eq!(lp(b.x + b.w, b.y), None, "按钮右沿半开不命中");
        assert_eq!(lp(b.x, b.y + b.h), None, "按钮下沿半开不命中");
        let r = l.rows[0];
        assert_eq!(lp(r.x + 10.0, r.y - 1.0), None, "行上沿外不命中");
        assert_eq!(lp(r.x + 10.0, r.y), Some(3), "行左上角含");
        assert_eq!(lp(r.x + 10.0, r.y + r.h - 1.0), Some(3), "行下沿最后一像素含");
        assert_eq!(lp(r.x + 10.0, r.y + r.h), Some(4), "下一行从半开上沿开始");
        assert_eq!(lp(r.x + 10.0, 174.0), Some(3), "设置行最后一像素");
        assert_eq!(lp(r.x + 10.0, 175.0), Some(4), "隐藏媒体条行从半开上沿开始");
        assert_eq!(lp(r.x + 10.0, 208.0), Some(4), "隐藏媒体条行最后一像素");
        assert_eq!(lp(r.x + 10.0, 209.0), Some(5), "退出行从半开上沿开始");
        assert_eq!(lp(r.x + 10.0, 242.0), Some(5), "退出行最后一像素");
        assert_eq!(lp(r.x + 10.0, 243.0), None, "末行下沿外不命中");
        // 6 个热区互不重叠。
        for i in 0..6 {
            for j in i + 1..6 {
                let (a, b) = (l.hits[i], l.hits[j]);
                assert!(!(a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h));
            }
        }
    }

    #[test]
    fn move_focus_skips_disabled_and_wraps() {
        let mut m = model_all_enabled();
        // 全部可用：0→1→2→3→4→5→0。
        assert_eq!(move_focus(&m, None, 1), Some(0));
        assert_eq!(move_focus(&m, None, -1), Some(5));
        assert_eq!(move_focus(&m, Some(0), 1), Some(1));
        assert_eq!(move_focus(&m, Some(5), 1), Some(0));
        assert_eq!(move_focus(&m, Some(0), -1), Some(5));
        // 禁用前两项：从 None 向下 → 2；从 0（不在可操作项里）→ 2；向上 → 5。
        m.can_previous = false;
        m.can_toggle = false;
        assert_eq!(move_focus(&m, None, 1), Some(2));
        assert_eq!(move_focus(&m, Some(0), 1), Some(2));
        assert_eq!(move_focus(&m, Some(2), -1), Some(5));
        assert_eq!(move_focus(&m, Some(2), 1), Some(3));
        // 全禁用（只有 3..5 操作行可用）。
        m.can_next = false;
        assert_eq!(move_focus(&m, None, 1), Some(3));
        assert_eq!(move_focus(&m, Some(3), -1), Some(5));
    }

    #[test]
    fn ease_out_is_monotonic_and_bounded() {
        assert_eq!(ease_out(0.0), 0.0);
        assert_eq!(ease_out(1.0), 1.0);
        let mut prev = 0.0;
        for i in 1..=20 {
            let v = ease_out(i as f32 / 20.0);
            assert!(v >= prev);
            assert!((0.0..=1.0).contains(&v));
            prev = v;
        }
        assert!(ease_out(0.5) > 0.5);
    }

    #[test]
    fn scale_alpha_scales_premultiplied_channels() {
        // 全不透明白 (a=255, r=g=b=255) 乘 0.5 → 四通道约 128。
        let mut px = [(255u32 << 24) | (255 << 16) | (255 << 8) | 255];
        scale_alpha(&mut px, 0.5);
        let a = (px[0] >> 24) & 0xff;
        let r = (px[0] >> 16) & 0xff;
        assert!((a as i32 - 128).abs() <= 1, "a={a}");
        assert!((r as i32 - 128).abs() <= 1, "r={r}");
        // alpha=1 不动。
        let mut same = [0x1122_3344u32];
        scale_alpha(&mut same, 1.0);
        assert_eq!(same[0], 0x1122_3344);
        // alpha=0 → 全透明。
        let mut zero = [0xFFAA_BBCCu32];
        scale_alpha(&mut zero, 0.0);
        assert_eq!(zero[0], 0);
        // 半透明预乘像素：a=128, r=64 → 乘 0.5 → a=64, r=32（保持 ≤ a）。
        let mut semi = [(128u32 << 24) | (64 << 16) | (32 << 8) | 16];
        scale_alpha(&mut semi, 0.5);
        assert_eq!((semi[0] >> 24) & 0xff, 64);
        assert_eq!((semi[0] >> 16) & 0xff, 32);
    }

    #[test]
    fn menu_keys_cover_keyboard_navigation() {
        for k in [
            KEY_ESCAPE, KEY_TAB, KEY_RETURN, KEY_SPACE, KEY_LEFT, KEY_UP, KEY_RIGHT, KEY_DOWN,
        ] {
            assert!(is_menu_key(k), "{k:#x}");
        }
        assert!(!is_menu_key(0x41)); // 'A'
        assert!(!is_menu_key(0x10)); // Shift
    }

    fn ev(kind: InputKind, x: i32, y: i32) -> InputEvent {
        InputEvent { kind, x, y }
    }

    fn headless_glass_session() -> Session {
        let layout = Layout::compute(96);
        let base = paint::build_base(&layout, Theme::Dark, Effect::Solid);
        let now = Instant::now();
        Session {
            hwnd: HWND(null_mut()),
            ui: MenuSession {
                layout,
                theme: Theme::Dark,
                base,
                model: MenuModel::default(),
                text_cache: paint::TextCache::new(),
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
            opened_done: false,
            tier: meowody_core::appearance::MotionTier::Full,
            reduced: false,
            instant: false,
            action_dispatched: false,
            timer_ms: 16,
            space_latched: false,
            left_latched: false,
            right_latched: false,
            last_mouse: POINT::default(),
            win_x: 0,
            win_y: 0,
            menu_screen: RECT::default(),
            mouse_hook: None,
            keyboard_hook: None,
            timer: 0,
            using_hook: false,
            poll_prev: [false; 3],
            poll_esc: false,
            poll_keys: [false; 9],
            poll_pos: POINT::default(),
            last_poll: now,
        }
    }

    /// v2.1 U1：菜单开 70ms 后 request_close——关闭首帧 alpha/offset 等于采样点，
    /// 后续单调到 0；NaN from_* 安全。
    #[test]
    fn v21_menu_interrupt_at_70ms_uses_sampled_alpha_and_offset() {
        let mut s = headless_glass_session();
        s.ui.layout.scale = 3.0; // 让 70ms 时 0.25 Epx 的偏移取整后为 1px，便于校验 offset 接续
        let now = Instant::now();
        s.open_at = now - std::time::Duration::from_millis(70);
        let sampled_alpha = current_alpha(&s, now);
        let sampled_offset = current_offset_px(&s, now);
        let want = ease_out(70.0 / OPEN_MS);
        assert!(
            (sampled_alpha - want).abs() < 0.02,
            "70ms alpha≈{want}，实得 {sampled_alpha}"
        );
        assert!(sampled_offset > 0);

        request_close(&mut s, CloseReason::Escape);
        let c = s.closing.expect("Full 档关闭有 100ms 尾帧");
        assert!(
            (c.from_alpha - sampled_alpha).abs() < 1.0 / 255.0,
            "关闭首帧 alpha 必须等于采样点：{} vs {}",
            c.from_alpha,
            sampled_alpha
        );
        assert!((c.from_offset_px - sampled_offset).abs() <= 1);
        assert!((current_alpha(&s, c.started) - c.from_alpha).abs() < 1e-6);
        assert_eq!(current_offset_px(&s, c.started), c.from_offset_px);
        let mut prev_a = c.from_alpha;
        let mut prev_off = c.from_offset_px.abs();
        for ms in [16u64, 32, 48, 64, 80, 96, 100, 120] {
            let t = c.started + std::time::Duration::from_millis(ms);
            let a = current_alpha(&s, t);
            let off = current_offset_px(&s, t).abs();
            assert!(a <= prev_a + 1e-6, "alpha 单调递减 {ms}ms");
            assert!(off <= prev_off, "offset 单调收敛 {ms}ms");
            if ms >= 100 {
                assert_eq!(a, 0.0);
                assert_eq!(off, 0);
            }
            prev_a = a;
            prev_off = off;
        }
        // NaN / 极端 from_* 安全。
        s.closing = Some(Closing {
            select: None,
            started: now,
            from_alpha: f32::NAN,
            from_offset_px: i32::MAX / 2,
        });
        let a = current_alpha(&s, now + std::time::Duration::from_millis(10));
        let off = current_offset_px(&s, now + std::time::Duration::from_millis(10));
        assert!(a.is_finite() && (0.0..=1.0).contains(&a));
        assert!(off.abs() < i32::MAX / 2);
    }

    /// v2.1 Q4：Reduced 档纯 alpha 100/80ms，offset 恒 0。
    #[test]
    fn v21_reduced_menu_uses_alpha_fade_without_offset() {
        let mut s = headless_glass_session();
        s.reduced = true;
        let now = Instant::now();
        s.open_at = now - std::time::Duration::from_millis(50);
        assert!((current_alpha(&s, now) - 0.5).abs() < 1e-3, "Reduced 100ms 线性 alpha");
        assert_eq!(current_offset_px(&s, now), 0, "Reduced 无位移");
        request_close(&mut s, CloseReason::Escape);
        let c = s.closing.expect("Reduced 80ms 尾帧");
        assert!((current_alpha(&s, c.started + std::time::Duration::from_millis(40)) - 0.25).abs() < 1e-3);
        assert_eq!(current_alpha(&s, c.started + std::time::Duration::from_millis(80)), 0.0);
    }

    #[test]
    fn v21_keyboard_home_end_skip_disabled_and_space_enter_unified() {
        let mut s = headless_glass_session();
        s.ui.model = model_all_enabled();
        // 无会话且播放键禁用时 Home 落第一个可用项「设置…」(3)，End 落「退出」(5)。
        s.ui.model.can_previous = false;
        s.ui.model.can_toggle = false;
        s.ui.model.can_next = false;
        process_event(&mut s, ev(InputKind::Key(KEY_HOME), 0, 0), &mut Vec::new());
        assert_eq!(s.ui.focus, Some(3), "Home 跳过禁用播放键");
        assert_eq!(s.ui.last_input, ActiveInput::Keyboard);
        assert!(s.ui.hover.is_none());
        process_event(&mut s, ev(InputKind::Key(KEY_END), 0, 0), &mut Vec::new());
        assert_eq!(s.ui.focus, Some(5), "End 落最后一个可用项");

        // 全部可用：Home=0 / End=5，Tab/Shift+Tab 双向循环。
        let mut s2 = headless_glass_session();
        s2.ui.model = model_all_enabled();
        process_event(&mut s2, ev(InputKind::Key(KEY_END), 0, 0), &mut Vec::new());
        assert_eq!(s2.ui.focus, Some(5));
        process_event(&mut s2, ev(InputKind::Key(KEY_TAB), 0, 0), &mut Vec::new());
        assert_eq!(s2.ui.focus, Some(0));
        process_event(&mut s2, ev(InputKind::Key(KEY_TAB_BACK), 0, 0), &mut Vec::new());
        assert_eq!(s2.ui.focus, Some(5));
        process_event(&mut s2, ev(InputKind::Key(KEY_HOME), 0, 0), &mut Vec::new());
        assert_eq!(s2.ui.focus, Some(0));

        // 无焦点 Enter / Space 默认激活主按钮（索引 1）。
        for key in [KEY_RETURN, KEY_SPACE] {
            let mut s3 = headless_glass_session();
            s3.ui.model = model_all_enabled();
            process_event(&mut s3, ev(InputKind::Key(key), 0, 0), &mut Vec::new());
            assert_eq!(s3.done, Some(CloseReason::Item(1)), "key={key:#x} 无焦点默认主按钮");
        }
        // 有焦点时 Space 激活当前焦点项（关闭菜单），而不是无视焦点只切播放。
        let mut s4 = headless_glass_session();
        s4.ui.model = model_all_enabled();
        s4.ui.focus = Some(3);
        s4.space_latched = false;
        process_event(&mut s4, ev(InputKind::Key(KEY_SPACE), 0, 0), &mut Vec::new());
        assert_eq!(s4.done, Some(CloseReason::Item(3)));
        assert!(s4.space_latched, "Space 置位 latch");
        process_event(&mut s4, ev(InputKind::KeyUp(KEY_SPACE), 0, 0), &mut Vec::new());
        assert!(!s4.space_latched, "KeyUp 复位 latch");
        let mut s5 = headless_glass_session();
        s5.ui.model = model_all_enabled();
        s5.ui.focus = Some(4);
        process_event(&mut s5, ev(InputKind::Key(KEY_RETURN), 0, 0), &mut Vec::new());
        assert_eq!(s5.done, Some(CloseReason::Item(4)));
    }

    #[test]
    fn v21_arrow_keys_latch_long_press_to_single_action() {
        let mut s = headless_glass_session();
        s.ui.model = model_all_enabled();
        let mut inline = Vec::new();
        process_event(&mut s, ev(InputKind::Key(KEY_LEFT), 0, 0), &mut inline);
        process_event(&mut s, ev(InputKind::Key(KEY_LEFT), 0, 0), &mut inline);
        process_event(&mut s, ev(InputKind::Key(KEY_LEFT), 0, 0), &mut inline);
        assert_eq!(inline, vec![GlassMenuAction::Previous], "长按 ← 只触发一次");
        assert!(s.done.is_none(), "← 内联切歌保持菜单打开");
        process_event(&mut s, ev(InputKind::KeyUp(KEY_LEFT), 0, 0), &mut inline);
        process_event(&mut s, ev(InputKind::Key(KEY_LEFT), 0, 0), &mut inline);
        assert_eq!(inline.len(), 2, "KeyUp 后可再次触发");
        process_event(&mut s, ev(InputKind::Key(KEY_RIGHT), 0, 0), &mut inline);
        process_event(&mut s, ev(InputKind::Key(KEY_RIGHT), 0, 0), &mut inline);
        assert_eq!(inline.len(), 3);
        assert_eq!(inline[2], GlassMenuAction::Next);
    }

    #[test]
    fn v21_unique_active_row_and_mouse_threshold_and_hysteresis() {
        let mut s = headless_glass_session();
        s.ui.model = model_all_enabled();
        s.menu_screen = RECT {
            left: 0,
            top: 0,
            right: 376,
            bottom: 302,
        };
        s.last_mouse = POINT { x: 100, y: 100 };
        s.ui.last_input = ActiveInput::Keyboard;
        s.ui.focus = Some(1);
        s.ui.focus_visible = true;
        s.ui.hover = None;
        assert_eq!(s.ui.active_row(), Some(1));
        // <4 Epx 手抖：不更新 hover / last_input。
        process_event(&mut s, ev(InputKind::Move, 102, 101), &mut Vec::new());
        assert_eq!(s.ui.last_input, ActiveInput::Keyboard);
        assert_eq!(s.ui.active_row(), Some(1));
        // >=4 Epx：切到鼠标、更新 hover，但保留 focus_visible（环是否画由 last_input 决定）。
        let l = s.ui.layout;
        let h1 = l.hits[1];
        let mx = (h1.x + h1.w * 0.5 + OFF_X).round() as i32;
        let my = (h1.y + h1.h * 0.5 + OFF_Y).round() as i32;
        process_event(&mut s, ev(InputKind::Move, mx, my), &mut Vec::new());
        assert_eq!(s.ui.last_input, ActiveInput::Mouse);
        assert_eq!(s.ui.hover, Some(1));
        assert_eq!(s.ui.active_row(), Some(1));
        assert!(s.ui.focus_visible);
        assert!(!s.ui.ring_visible(), "鼠标活跃时不得画键盘焦点环");
        // 即使 hover 与 focus 不同，active_row 也只返回一个。
        s.ui.hover = Some(5);
        s.ui.focus = Some(1);
        assert_eq!(s.ui.active_row(), Some(5));
        s.ui.last_input = ActiveInput::Keyboard;
        assert_eq!(s.ui.active_row(), Some(1));

        // 指针按下滞回：按下第 3 项后，移出视觉行 8 Epx（仍在 10 Epx 内）保持 pressed 并提交。
        let h3 = l.hits[3];
        let px = (h3.x + 20.0 + OFF_X).round() as i32;
        let py = (h3.y + 20.0 + OFF_Y).round() as i32;
        process_event(&mut s, ev(InputKind::LDown, px, py), &mut Vec::new());
        assert_eq!(s.ui.pressed, Some(3));
        let out8_y = (h3.y + h3.h + 8.0 + OFF_Y).round() as i32;
        process_event(&mut s, ev(InputKind::Move, px, out8_y), &mut Vec::new());
        assert_eq!(s.ui.pressed, Some(3), "8 Epx 滞回内保持 pressed");
        process_event(&mut s, ev(InputKind::LUp, px, out8_y), &mut Vec::new());
        assert_eq!(s.done, Some(CloseReason::Item(3)), "滞回内松手提交原按下项");
        // 移出 >10 Epx 取消 pressed，松手不提交。
        let mut s2 = headless_glass_session();
        s2.ui.model = model_all_enabled();
        s2.menu_screen = s.menu_screen;
        s2.last_mouse = POINT { x: px, y: py };
        process_event(&mut s2, ev(InputKind::LDown, px, py), &mut Vec::new());
        assert_eq!(s2.ui.pressed, Some(3));
        let out12_y = (h3.y + h3.h + 12.0 + OFF_Y).round() as i32;
        process_event(&mut s2, ev(InputKind::Move, px, out12_y), &mut Vec::new());
        assert_eq!(s2.ui.pressed, None, "移出 >10 Epx 取消 pressed");
        process_event(&mut s2, ev(InputKind::LUp, px, out12_y), &mut Vec::new());
        assert!(s2.done.is_none(), "取消后松手不得提交");
    }

    #[test]
    fn v21_menu_tick_ms_is_16_while_animating_and_50_when_stable() {
        use meowody_core::appearance::MotionTier as T;
        assert_eq!(menu_tick_ms(T::Full, false, false, 60), 16);
        assert_eq!(menu_tick_ms(T::Full, true, true, 60), 16);
        assert_eq!(menu_tick_ms(T::Full, true, false, 60), 50);
        assert_eq!(menu_tick_ms(T::Reduced, false, false, 60), 16);
        assert_eq!(menu_tick_ms(T::Reduced, true, false, 60), 50);
        assert_eq!(menu_tick_ms(T::Instant, true, false, 60), 50, "Instant 无需动画帧");
        // P5：菜单动画期跟随显示器刷新率（165Hz→6ms、240Hz→4ms），稳定期仍 50ms 低功耗。
        assert_eq!(menu_tick_ms(T::Full, false, false, 165), 6);
        assert_eq!(menu_tick_ms(T::Full, false, false, 240), 4);
        assert_eq!(menu_tick_ms(T::Full, true, false, 240), 50);
    }

    #[test]
    fn v21_hotkey_hint_and_removed_chevron_affect_pixels_correctly() {
        let layout = Layout::compute(96);
        let base = paint::build_base(&layout, Theme::Dark, Effect::Solid);
        let render = |hotkeys: bool| {
            let mut model = model_all_enabled();
            model.hotkeys_enabled = hotkeys;
            let mut ui = MenuSession {
                layout,
                theme: Theme::Dark,
                base: base.clone(),
                model,
                text_cache: paint::TextCache::new(),
                hover: None,
                pressed: None,
                focus: None,
                focus_visible: false,
                last_input: ActiveInput::Mouse,
            };
            paint::render_frame(&mut ui)
        };
        let off = render(false);
        let on = render(true);
        let region_sum = |px: &[u32], r: FRect| -> u64 {
            let s = layout.scale;
            let x0 = ((r.x + OFF_X) * s) as i32;
            let y0 = ((r.y + OFF_Y) * s) as i32;
            let x1 = ((r.x + r.w + OFF_X) * s) as i32;
            let y1 = ((r.y + r.h + OFF_Y) * s) as i32;
            let mut sum = 0u64;
            for y in y0..y1 {
                for x in x0..x1 {
                    let p = px[y as usize * layout.win_w as usize + x as usize];
                    sum = sum.wrapping_add((p & 0x00ff_ffff) as u64);
                }
            }
            sum
        };
        // 「隐藏媒体条」行尾出现 Ctrl+Alt+H 提示 → 像素改变。
        let hide_row = layout.rows[ACTIONS
            .iter()
            .position(|a| *a == GlassMenuAction::HideMediaBar)
            .unwrap()
            - 3];
        let hide_tail = FRect {
            x: hide_row.x + hide_row.w - 90.0,
            y: hide_row.y,
            w: 80.0,
            h: hide_row.h,
        };
        assert_ne!(
            region_sum(&off, hide_tail),
            region_sum(&on, hide_tail),
            "hotkeys_enabled 时隐藏行应绘制提示"
        );
        // 「设置…」右侧不再画 Chevron：hotkeys 开关不应影响该区域（渲染完全一致）。
        let settings_row = layout.rows[ACTIONS
            .iter()
            .position(|a| *a == GlassMenuAction::OpenSettings)
            .unwrap()
            - 3];
        let settings_tail = FRect {
            x: settings_row.x + settings_row.w - 40.0,
            y: settings_row.y,
            w: 30.0,
            h: settings_row.h,
        };
        assert_eq!(region_sum(&off, settings_tail), region_sum(&on, settings_tail));
        // 设置行右侧安全区在静态底图上不含高亮图标（与整行空白底色一致）：比较有/无 hover 设置行尾部不变。
        assert_eq!(
            region_sum(&off, settings_tail),
            region_sum(&render(false), settings_tail)
        );
    }
}
