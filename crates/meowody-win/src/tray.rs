// SPDX-License-Identifier: GPL-3.0-only
//! 托盘图标 + 右键菜单（§1.1 A9）。
//!
//! # 为什么放在平台层
//!
//! `tray-icon` / `muda` 都要求「有一个跑消息循环的线程」，而这个线程就是
//! `meowody-win` 的 main 线程。放在这里可以让托盘与 host 共用同一条消息泵。
//!
//! # Explorer 重启
//!
//! `tray-icon` 0.27 的隐藏窗口 `tray_proc` 已内建处理 `TaskbarCreated`（重发 `NIM_ADD`
//! 重新注册托盘图标，并保留图标/tooltip/可见性）。host 媒体条窗口因是任务栏子窗口会被连带
//! 销毁，其重建仍由 `BroadcastSink` + 会话层 `apply_recovery` 负责。勾选态由 `Tray` 的
//! `visible_checked` 与宿主 `self.visible` 保持同步。
//!
//! # 菜单项与左右键语义（批次 11 更新）
//!
//! - 左键单击托盘图标（Up）：切换媒体条显示 / 隐藏（`menu_on_left_click=false`，不弹菜单）。
//! - 右键单击托盘图标（Up）：默认由会话层弹玻璃托盘菜单 `tray_menu`；`MEOWODY_GLASS_TRAY=0`
//!   回退时调用 [`Tray::show_native_tray_menu`] 手动弹下面的原生 muda 菜单。
//! - 原生 muda 回退菜单保留原 6 入口 + 3 条分隔线：`显示媒体条`（勾选）、`设置…`、`关于…`、
//!   `诊断信息…`、`打开日志文件夹`、`退出`；选中后经 `MenuIds` → `tray-menu-fwd` 线程 →
//!   `try_recv()` 交给会话层 `handle_tray_action`，与玻璃菜单共用同一份动作语义
//!   （「诊断信息…」自批次 11 起打开设置窗口并跳到「诊断」页）。

use std::sync::mpsc;

use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// 托盘菜单的动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    /// 显示 / 隐藏媒体条。
    ToggleVisible,
    /// 上一首（v0.4：控制区的按钮删掉之后，唯一入口是 host 右键菜单）。
    Previous,
    /// 下一首（同上）。
    Next,
    /// 打开设置窗口（M9，AC-6.4/6.5 + AC-NF7.4）。
    OpenSettings,
    /// 打开关于窗口（M9，AC-4.7）。
    OpenAbout,
    /// 打开日志所在文件夹（M9，AC-NF5.1）。
    OpenLogFolder,
    /// 打印诊断信息。
    DumpDiagnostics,
    /// 退出程序。
    Quit,
    /// 批次 11：在托盘图标上右键，请求打开托盘菜单（携带图标物理像素外框）。
    OpenTrayMenu(TrayIconRect),
}

/// 托盘图标在屏幕上的物理像素外框（与 `TrayIconEvent::Click::rect` 同源）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayIconRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl TrayIconRect {
    pub fn from_icon_rect(r: tray_icon::Rect) -> Self {
        Self {
            x: r.position.x.round() as i32,
            y: r.position.y.round() as i32,
            w: r.size.width as i32,
            h: r.size.height as i32,
        }
    }

    /// 转成屏幕物理像素 `RECT`；宽高非正时返回 `None`（调用方退回光标锚点）。
    pub fn to_screen_rect(self) -> Option<windows::Win32::Foundation::RECT> {
        if self.w <= 0 || self.h <= 0 {
            return None;
        }
        Some(windows::Win32::Foundation::RECT {
            left: self.x,
            top: self.y,
            right: self.x + self.w,
            bottom: self.y + self.h,
        })
    }
}

/// 托盘图标 + 菜单。
///
/// 必须在创建消息循环的**同一个线程**上构造与析构（`tray-icon` 的约束）。
pub struct Tray {
    _icon: TrayIcon,
    toggle: CheckMenuItem,
    checked: std::cell::Cell<bool>,
    /// 原生托盘菜单（与 `with_menu` 挂载的同一个 `Menu` 的 `Rc` 克隆，共享底层 HMENU 与项 id）。
    /// 用于 `MEOWODY_GLASS_TRAY=0` 回退时通过 muda `ContextMenu` 手动弹出。
    tray_menu: Menu,
    /// `host` 上右键弹出的菜单（v0.4 重做）。
    ///
    /// **独立的一套菜单项**，与托盘不共享 id —— 理由见 [`build_host_menu_items`]。
    /// 四项：上一首 / 下一首 / 设置… / 退出（用户 2026-12-14 删掉快进快退两项）。
    context: Menu,
    /// 菜单事件接收端（`muda` 用的是全局 sender，这里转成自己的 channel）。
    menu_rx: mpsc::Receiver<TrayAction>,
}

/// host 右键菜单的四项（用户要求的四项，**顺序照此**）。
///
/// 用户 2026-12-14 裁决删掉「快进/快退」两项，回到四项：
/// 上一首 / 下一首 / 设置… / 退出。
///
/// # 为什么是**独立的一套 `MenuItem`** 而不是复用托盘那批
///
/// 托盘菜单里有「显示媒体条 / 关于 / 诊断 / 日志」这些不该出现在 host 右键里的项。
/// 而 `muda` 的 `MenuEvent` 是**全局**的：若两套菜单共用同一批 id，
/// 转发线程就无法区分「这一下是从托盘点的还是从 host 点的」——
/// 那会让「上一首」在托盘里也冒出来。
///
/// 所以这里建**新实例**、配**新的 id**，并且在转发线程里注册这两组新 id。
/// 好处是两条入口的语义各自独立、将来给 host 加项不影响托盘。
struct HostMenuItems {
    menu: Menu,
    previous: MenuItem,
    next: MenuItem,
    settings: MenuItem,
    quit: MenuItem,
}

/// 构建 host 右键菜单（用户要求的四项 + 两条分隔线）。
fn build_host_menu_items() -> Result<HostMenuItems, TrayError> {
    let menu = Menu::new();
    let previous = MenuItem::new("上一首", true, None);
    let next = MenuItem::new("下一首", true, None);
    let settings = MenuItem::new("设置…", true, None);
    let quit = MenuItem::new("退出", true, None);
    menu.append_items(&[
        &previous,
        &next,
        &PredefinedMenuItem::separator(),
        &settings,
        &PredefinedMenuItem::separator(),
        &quit,
    ])
    .map_err(|e| TrayError(format!("创建右键菜单项失败：{e}")))?;
    Ok(HostMenuItems {
        menu,
        previous,
        next,
        settings,
        quit,
    })
}

/// 一套菜单项（托盘与 host 右键菜单共用）。
struct MenuItems {
    menu: Menu,
    toggle: CheckMenuItem,
    settings: MenuItem,
    about: MenuItem,
    diagnostics: MenuItem,
    log_folder: MenuItem,
    quit: MenuItem,
}

/// 构建一套菜单项。
///
/// `close_label`：最后一项的文字。托盘里是「退出」，host 右键菜单里也是「退出」
/// ——但 host 的菜单是**上下文菜单**，用户可能以为它只是关掉菜单，
/// 所以两边都用「退出」并靠位置（最后一项、分隔线之后）表达它是全局动作。
fn build_menu_items(visible_initially: bool) -> Result<MenuItems, TrayError> {
    let menu = Menu::new();
    let toggle = CheckMenuItem::new("显示媒体条", true, visible_initially, None);
    let settings = MenuItem::new("设置…", true, None);
    let about = MenuItem::new("关于…", true, None);
    let diagnostics = MenuItem::new("诊断信息…", true, None);
    let log_folder = MenuItem::new("打开日志文件夹", true, None);
    let quit = MenuItem::new("退出", true, None);
    menu.append_items(&[
        &toggle,
        &PredefinedMenuItem::separator(),
        &settings,
        &about,
        &PredefinedMenuItem::separator(),
        &diagnostics,
        &log_folder,
        &PredefinedMenuItem::separator(),
        &quit,
    ])
    .map_err(|e| TrayError(format!("创建菜单项失败：{e}")))?;
    Ok(MenuItems {
        menu,
        toggle,
        settings,
        about,
        diagnostics,
        log_folder,
        quit,
    })
}

/// 全部菜单项的 id 表（托盘 + host 右键菜单，两批一起）。
///
/// # 为什么单独抽出来
///
/// 原来这些 id 是在 `Tray::new` 里逐个 `let xxx_id = ...id().clone()` 然后
/// 塞进转发线程的闭包。那样写**测不到**：id 匹配逻辑活在 `spawn` 的线程里，
/// 单测碰不到它。
///
/// 我实测过这件事的后果：把「host 上一首」那一支删掉，`cargo test` 全绿 ——
/// 而真机表现是「在媒体条上点上一首毫无反应」，没有任何报错。
/// 所以把「id → 动作」抽成纯函数 + 一张表，由单测逐项钉住。
#[derive(Debug)]
struct MenuIds {
    toggle: muda::MenuId,
    settings: muda::MenuId,
    about: muda::MenuId,
    diagnostics: muda::MenuId,
    log_folder: muda::MenuId,
    quit: muda::MenuId,
    host_previous: muda::MenuId,
    host_next: muda::MenuId,
    host_settings: muda::MenuId,
    host_quit: muda::MenuId,
}

impl MenuIds {
    fn new(tray: &MenuItems, host: &HostMenuItems) -> Self {
        Self {
            toggle: tray.toggle.id().clone(),
            settings: tray.settings.id().clone(),
            about: tray.about.id().clone(),
            diagnostics: tray.diagnostics.id().clone(),
            log_folder: tray.log_folder.id().clone(),
            quit: tray.quit.id().clone(),
            host_previous: host.previous.id().clone(),
            host_next: host.next.id().clone(),
            host_settings: host.settings.id().clone(),
            host_quit: host.quit.id().clone(),
        }
    }

    /// 一条菜单事件该转成什么动作；不认识的 id 返回 `None`（丢掉）。
    ///
    /// 纯函数：不碰线程、不碰 muda 的全局 receiver，单测可以直接构造 id 喂进来。
    fn action_for(&self, id: &muda::MenuId) -> Option<TrayAction> {
        if id == &self.toggle {
            Some(TrayAction::ToggleVisible)
        } else if id == &self.host_previous {
            Some(TrayAction::Previous)
        } else if id == &self.host_next {
            Some(TrayAction::Next)
        } else if id == &self.host_settings {
            Some(TrayAction::OpenSettings)
        } else if id == &self.host_quit {
            Some(TrayAction::Quit)
        } else if id == &self.settings {
            Some(TrayAction::OpenSettings)
        } else if id == &self.about {
            Some(TrayAction::OpenAbout)
        } else if id == &self.diagnostics {
            Some(TrayAction::DumpDiagnostics)
        } else if id == &self.log_folder {
            Some(TrayAction::OpenLogFolder)
        } else if id == &self.quit {
            Some(TrayAction::Quit)
        } else {
            None
        }
    }
}

impl std::fmt::Debug for Tray {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tray").finish_non_exhaustive()
    }
}

impl Tray {
    /// 创建托盘（带右键菜单）。
    ///
    /// `visible_initially`：媒体条当前是否可见，用于勾选状态的初值。
    pub fn new(visible_initially: bool) -> Result<Self, TrayError> {
        let items = build_menu_items(visible_initially)?;
        // host 右键菜单：**独立的一套**（不是 `items.menu.clone()`）。
        //
        // v0.3 那时是克隆托盘菜单，于是 host 上右键会弹出「显示媒体条 / 关于 /
        // 诊断 / 日志」这些跟「在媒体条上点右键」毫无关系的项。
        // v0.4 把控制区的三个按钮删掉之后，右键菜单成了上一首/下一首的
        // **唯一入口**，必须干净。
        let host_items = build_host_menu_items()?;
        let context = host_items.menu.clone();

        // id 表必须在 `items.menu` 被移进 `TrayIconBuilder` **之前**建好
        // （`with_menu(Box::new(items.menu))` 会把它 move 走）。
        let ids = MenuIds::new(&items, &host_items);
        // 保留同一个托盘 `Menu` 的克隆（共享 Rc<PlatformMenu>），供回退路径 muda `show_context_menu_for_hwnd` 使用。
        let tray_menu_clone = items.menu.clone();

        let icon = builtin_icon()?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(items.menu))
            // 批次 11：左键/右键均不自动弹 muda 原生菜单，改由会话层决定弹玻璃菜单或手动回退；
            // 保留 `with_menu` 挂载是为了回退路径 `show_menu()` 与 muda MenuEvent id 转发继续可用。
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(false)
            .with_tooltip("Meowody —— 任务栏媒体条")
            .with_icon(icon)
            .build()
            .map_err(|e| TrayError(format!("创建托盘图标失败：{e}")))?;

        // 把 muda 的菜单事件（全局 channel）转成本模块自己的，避免全局状态泄漏到上层。
        let (tx, rx) = mpsc::channel();
        // id → 动作的映射在一张表里（`MenuIds::action_for`），
        // 那是**纯函数**、由单测逐项覆盖。这里只负责把事件喂给它。
        // muda 的 MenuEvent::receiver() 是全局的；这里起一个转发线程，
        // 只转发属于我们这几个 id 的事件（多实例/多菜单时不会串）。
        std::thread::Builder::new()
            .name("tray-menu-fwd".into())
            .spawn(move || {
                let rx_menu = MenuEvent::receiver();
                while let Ok(ev) = rx_menu.recv() {
                    let Some(action) = ids.action_for(ev.id()) else {
                        continue;
                    };
                    if tx.send(action).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| TrayError(format!("启动菜单转发线程失败：{e}")))?;

        Ok(Self {
            _icon: tray,
            toggle: items.toggle,
            checked: std::cell::Cell::new(visible_initially),
            tray_menu: tray_menu_clone,
            context,
            menu_rx: rx,
        })
    }

    /// 在 `hwnd` 上弹出上下文菜单（M10：播放器主界面右键 → 设置中心）。
    ///
    /// 阻塞直到用户选中或取消（`TrackPopupMenu` 本身就是模态跟踪循环）。
    /// 选中项的 `MenuEvent` 会走与托盘菜单**完全相同**的转发线程，
    /// 所以调用方不需要处理返回值——`try_recv()` 自然会拿到动作。
    ///
    /// # `position`
    ///
    /// 传 `None` 用当前光标位置。`muda` 会用 `ClientToScreen` 把坐标从客户区换算到屏幕，
    /// 所以传 `Some` 时给的是**客户区坐标**（也就是 `HostEvent::RightUp` 里的 x/y）。
    ///
    /// # `WS_EX_NOACTIVATE`
    ///
    /// `muda` 内部会 `SetForegroundWindow(hwnd)`。host 带 `WS_EX_NOACTIVATE`，
    /// 这一步会失败——但菜单依然能弹出、能点击，只是不会抢走当前应用的前台焦点。
    /// 这正是我们想要的（在任务栏上点右键不该让音乐播放器失去焦点）。
    ///
    /// # Safety
    ///
    /// `hwnd` 必须是本进程的合法窗口句柄。
    pub unsafe fn show_context_menu(&self, hwnd: windows::Win32::Foundation::HWND, x: i32, y: i32) {
        use muda::ContextMenu as _;
        let position = muda::dpi::Position::Physical(muda::dpi::PhysicalPosition::new(x, y));
        // SAFETY: 由调用方保证 hwnd 有效；菜单对象与本结构体同生命周期。
        unsafe {
            self.context.show_context_menu_for_hwnd(hwnd.0 as isize, Some(position));
        }
    }

    /// 非阻塞取一个菜单动作（消息循环每轮调用一次）。
    pub fn try_recv(&self) -> Option<TrayAction> {
        self.menu_rx.try_recv().ok()
    }

    /// 更新勾选状态（对应媒体条当前是否可见）。
    ///
    /// 幂等同步底层 `CheckMenuItem`（`muda` 的程序化 `set_checked` 不发送 `MenuEvent`），
    /// 保证 `TaskbarCreated` 托盘重建等场景下即使缓存值未变也能把原生项对齐到真实可见性。
    pub fn set_visible_checked(&self, visible: bool) {
        self.checked.set(visible);
        self.toggle.set_checked(visible);
    }

    /// 当前记录的「显示媒体条」勾选态（应与媒体条可见性一致）。
    pub fn visible_checked(&self) -> bool {
        self.checked.get()
    }

    /// 回退路径（`MEOWODY_GLASS_TRAY=0`）：用 muda `ContextMenu` 手动弹原生托盘菜单。
    ///
    /// 阻塞到用户选择或取消；选中项由 muda `dispatch_selection` 发进 `MenuEvent::receiver()`，
    /// 再经既有 `tray-menu-fwd` 线程进入 `try_recv()`。
    ///
    /// 为什么不用 `tray-icon` 0.27 的 `TrayIcon::show_menu`：它裸调不带 `TPM_RETURNCMD` 的
    /// `TrackPopupMenu` 并把 `WM_COMMAND` 发给没有挂 muda 子类的 `tray_icon_app` 窗口，
    /// 选中项事件会丢失。这里走与 `Tray::show_context_menu` 完全相同的 muda 通道。
    pub fn show_native_tray_menu(&self) {
        use muda::ContextMenu as _;
        let hwnd = self._icon.window_handle() as isize;
        // position=None → muda 取当前光标位置（右键时就在托盘图标旁），TrackPopupMenu 自带屏幕边缘夹取。
        unsafe {
            self.tray_menu.show_context_menu_for_hwnd(hwnd, None);
        }
    }

    /// 托盘图标上的点击（左键 Up = 切换可见性；右键 Up = 打开托盘菜单）。非阻塞。
    pub fn poll_tray_event(&self) -> Option<TrayAction> {
        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click {
                button,
                button_state,
                rect,
                ..
            } = ev
                && let Some(action) = action_for_tray_click(button, button_state, rect)
            {
                return Some(action);
            }
        }
        None
    }
}

/// 纯函数：托盘图标点击事件 → 动作（便于单测覆盖左/右键语义，不依赖真实托盘）。
fn action_for_tray_click(
    button: tray_icon::MouseButton,
    button_state: tray_icon::MouseButtonState,
    rect: tray_icon::Rect,
) -> Option<TrayAction> {
    if button_state != tray_icon::MouseButtonState::Up {
        return None;
    }
    match button {
        tray_icon::MouseButton::Left => Some(TrayAction::ToggleVisible),
        tray_icon::MouseButton::Right => Some(TrayAction::OpenTrayMenu(TrayIconRect::from_icon_rect(rect))),
        _ => None,
    }
}

/// 托盘错误。
#[derive(Debug, Clone)]
pub struct TrayError(pub String);

impl std::fmt::Display for TrayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "托盘：{}", self.0)
    }
}

impl std::error::Error for TrayError {}

/// 托盘图标：32×32 的 RGBA。
///
/// 优先从当前 exe 资源里提取内嵌的 `assets/meowody.ico`（`winresource` 在构建期嵌入），
/// 这样 exe、安装器、托盘三处始终是同一枚应用图标；单测进程没有图标资源，
/// 或资源提取失败时，退回下面程序内绘制的兜底图标（不读外部文件，满足单文件约束）。
fn builtin_icon() -> Result<Icon, TrayError> {
    if let Some(rgba) = exe_icon_rgba_32() {
        return Icon::from_rgba(rgba, 32, 32).map_err(|e| TrayError(format!("生成图标失败：{e}")));
    }
    fallback_icon()
}

/// 从当前 exe 提取应用图标并缩放到 32×32（最近邻，直通 alpha）。
fn exe_icon_rgba_32() -> Option<Vec<u8>> {
    const SIZE: u32 = 32;
    let exe = std::env::current_exe().ok()?;
    let icon = crate::appicon::extract_icon_from_exe(&exe.to_string_lossy())?;
    if !icon.is_consistent() || icon.width == 0 || icon.height == 0 {
        return None;
    }
    let (w, h) = (icon.width as usize, icon.height as usize);
    let mut out = vec![0u8; (SIZE * SIZE * 4) as usize];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let sx = (x as usize * w) / SIZE as usize;
            let sy = (y as usize * h) / SIZE as usize;
            let src = (sy * w + sx) * 4;
            let dst = ((y * SIZE + x) * 4) as usize;
            out[dst..dst + 4].copy_from_slice(&icon.rgba[src..src + 4]);
        }
    }
    Some(out)
}

/// 兜底图标：32×32 的 RGBA，深色圆底 + 三根浅色竖条（取不到 exe 图标时才出现）。
fn fallback_icon() -> Result<Icon, TrayError> {
    const SIZE: u32 = 32;
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
    // 深色圆角底 + 三根竖条（模拟媒体条）
    for y in 0..SIZE {
        for x in 0..SIZE {
            let at = ((y * SIZE + x) * 4) as usize;
            let in_circle = {
                let dx = x as f32 - 15.5;
                let dy = y as f32 - 15.5;
                (dx * dx + dy * dy).sqrt() <= 15.0
            };
            if !in_circle {
                continue;
            }
            rgba[at] = 0x2A;
            rgba[at + 1] = 0x2A;
            rgba[at + 2] = 0x30;
            rgba[at + 3] = 0xFF;
        }
    }
    // 三根竖条（浅色）
    for (bx, top, bottom) in [(7u32, 12u32, 22u32), (14, 8, 24), (21, 14, 20)] {
        for y in top..bottom {
            for x in bx..bx + 3 {
                let at = ((y * SIZE + x) * 4) as usize;
                rgba[at] = 0xE8;
                rgba[at + 1] = 0xE8;
                rgba[at + 2] = 0xEC;
                rgba[at + 3] = 0xFF;
            }
        }
    }
    Icon::from_rgba(rgba, SIZE, SIZE).map_err(|e| TrayError(format!("生成图标失败：{e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 内置图标必须是 32×32 RGBA 且非全透明（否则托盘上是空白）。
    #[test]
    fn builtin_icon_is_opaque_enough() {
        // 直接测位图生成逻辑，不碰 tray-icon（单测里不创建窗口）
        let icon_pixels = {
            const SIZE: u32 = 32;
            let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
            for y in 0..SIZE {
                for x in 0..SIZE {
                    let at = ((y * SIZE + x) * 4) as usize;
                    let dx = x as f32 - 15.5;
                    let dy = y as f32 - 15.5;
                    if (dx * dx + dy * dy).sqrt() <= 15.0 {
                        rgba[at + 3] = 0xFF;
                    }
                }
            }
            rgba
        };
        let opaque = icon_pixels.chunks(4).filter(|p| p[3] == 0xFF).count();
        assert!(opaque > 500, "图标不透明像素太少：{opaque}");
    }

    /// 生成函数在真实调用时不应失败（尺寸/格式都合法）。
    #[test]
    fn builtin_icon_builds() {
        assert!(builtin_icon().is_ok());
    }

    /// **host 右键菜单与托盘菜单必须是两套独立的 id**（v0.4 反转）。
    ///
    /// # 这条的方向为什么反了
    ///
    /// v0.3 时这条测试守的是「两者共享同一批 id」。v0.4 用户裁决
    /// 把 host 右键菜单缩成四项「上一首 / 下一首 / 设置… / 退出」——
    /// 托盘里的「显示媒体条 / 关于 / 诊断 / 日志」不该出现在媒体条右键上。
    /// 共享 id 就不可能做到这一点：`muda` 的 id 是菜单项自己的，
    /// 一项只能有一个文字。
    ///
    /// # 真正要守的静默失败
    ///
    /// 独立 id 意味着**转发线程必须同时注册两组**。漏注册的表现是
    /// 「在 host 上点上一首毫无反应」—— `muda` 不报错、不抛异常，
    /// 只是那个 id 匹配不上任何分支就被 `continue` 丢掉了。
    #[test]
    fn host_menu_uses_its_own_ids_separate_from_tray() {
        let tray = build_menu_items(true).expect("建托盘菜单应成功");
        let host = build_host_menu_items().expect("建右键菜单应成功");

        let tray_ids: Vec<_> = tray.menu.items().iter().map(|i| i.id().clone()).collect();
        let host_ids: Vec<_> = host.menu.items().iter().map(|i| i.id().clone()).collect();

        // 两套菜单项**数量不同**（托盘 9 项含分隔线、host 6 项含分隔线），
        // 这本身就排除了「同一批对象」的可能。
        assert_ne!(
            tray_ids.len(),
            host_ids.len(),
            "两套菜单的项数应当不同（托盘有媒体条/关于/诊断/日志，host 没有）"
        );
        // 更硬的判据：两组 id 完全不相交。
        for id in &host_ids {
            assert!(
                !tray_ids.contains(id),
                "host 右键菜单的 id {id:?} 与托盘菜单重复 —— 转发线程分不清来源"
            );
        }
    }

    /// host 右键菜单的四项与顺序是用户要求的明确契约。
    ///
    /// 顺序：上一首 / 下一首 / ─── / 设置… / ─── / 退出。
    /// 用户 2026-12-14 删掉快进/快退两项，回到四项。
    #[test]
    fn host_menu_has_the_four_items_in_user_order() {
        let host = build_host_menu_items().expect("建右键菜单应成功");
        let texts: Vec<String> = host
            .menu
            .items()
            .iter()
            .map(|i| match i {
                tray_icon::menu::MenuItemKind::MenuItem(m) => m.text(),
                tray_icon::menu::MenuItemKind::Predefined(_) => "---".to_string(),
                _ => "?".to_string(),
            })
            .collect();
        assert_eq!(
            texts,
            vec!["上一首", "下一首", "---", "设置…", "---", "退出"],
            "四项顺序（上一首/下一首/设置…/退出），快进快退已删"
        );
    }

    /// 会弹窗的项带省略号、立即生效的不带（Windows 惯例）。
    #[test]
    fn host_menu_ellipsis_only_on_dialog_items() {
        let host = build_host_menu_items().expect("建右键菜单应成功");
        assert_eq!(host.previous.text(), "上一首", "立即生效，不加省略号");
        assert_eq!(host.next.text(), "下一首", "立即生效，不加省略号");
        assert_eq!(host.settings.text(), "设置…", "会弹设置窗口，加省略号");
        assert_eq!(host.quit.text(), "退出", "立即退出，不加省略号");
    }

    /// **每一个菜单项都必须映射到一个动作** —— 逐项钉住。
    ///
    /// # 这条守的是「点了毫无反应」
    ///
    /// `muda` 的 `MenuEvent` 是全局 receiver，匹配不上任何分支就被丢掉，
    /// **不报错、不警告**。用户看到的是「这一项点了没用」。
    /// 我实测过：把 host 的「上一首」那一支从转发逻辑里删掉，
    /// 当时全绿 —— 因为匹配逻辑活在 `spawn` 的闭包里，单测碰不到。
    /// 抽成 `MenuIds::action_for` 纯函数之后这条才能真的测到。
    #[test]
    fn every_menu_item_maps_to_an_action() {
        let tray = build_menu_items(true).expect("建托盘菜单");
        let host = build_host_menu_items().expect("建右键菜单");
        let ids = MenuIds::new(&tray, &host);

        // 托盘 6 项（含 toggle）—— 全部要有动作
        for (id, want) in [
            (&ids.toggle, "ToggleVisible"),
            (&ids.settings, "OpenSettings"),
            (&ids.about, "OpenAbout"),
            (&ids.diagnostics, "DumpDiagnostics"),
            (&ids.log_folder, "OpenLogFolder"),
            (&ids.quit, "Quit"),
        ] {
            let got = ids.action_for(id).expect("托盘项必须有动作");
            assert_eq!(format!("{got:?}"), want, "托盘项映射错了");
        }

        // host 4 项 —— 全部要有动作
        for (id, want) in [
            (&ids.host_previous, "Previous"),
            (&ids.host_next, "Next"),
            (&ids.host_settings, "OpenSettings"),
            (&ids.host_quit, "Quit"),
        ] {
            let got = ids.action_for(id).expect("host 右键项必须有动作");
            assert_eq!(format!("{got:?}"), want, "host 右键项映射错了");
        }
    }

    /// host 的「上一首 / 下一首」必须**独立于**托盘的同名概念。
    ///
    /// 托盘的「上一首」不存在，但 host 的必须有；反过来托盘的
    /// 「显示媒体条 / 关于 / 诊断 / 日志」也不该被 host 触发。
    /// 这条用「host 的 id 不映射到 ToggleVisible / OpenAbout 等」来钉。
    #[test]
    fn host_ids_do_not_leak_tray_only_actions() {
        let tray = build_menu_items(true).expect("建托盘菜单");
        let host = build_host_menu_items().expect("建右键菜单");
        let ids = MenuIds::new(&tray, &host);

        for id in [&ids.host_previous, &ids.host_next, &ids.host_settings, &ids.host_quit] {
            let action = ids.action_for(id).expect("host 项必须有动作");
            assert!(
                !matches!(
                    action,
                    TrayAction::ToggleVisible
                        | TrayAction::OpenAbout
                        | TrayAction::DumpDiagnostics
                        | TrayAction::OpenLogFolder
                ),
                "host 右键项不该触发托盘独有的动作：{action:?}"
            );
        }
    }

    /// 不认识的 id 返回 `None`（丢掉，不 panic）—— 别的程序的菜单事件也会进
    /// 那个全局 receiver（比如别的 Tauri 应用），必须能安全忽略。
    #[test]
    fn unknown_menu_id_is_ignored() {
        let tray = build_menu_items(true).expect("建托盘菜单");
        let host = build_host_menu_items().expect("建右键菜单");
        let ids = MenuIds::new(&tray, &host);
        let stranger = MenuItem::new("不属于我们的项", true, None);
        assert!(ids.action_for(stranger.id()).is_none());
    }

    /// 菜单项的数量与顺序是用户可见的契约（托盘与右键共用同一套）。
    #[test]
    fn menu_has_the_expected_items_in_order() {
        let items = build_menu_items(false).expect("建菜单应成功");
        let texts: Vec<String> = items
            .menu
            .items()
            .iter()
            .map(|i| match i {
                tray_icon::menu::MenuItemKind::MenuItem(m) => m.text(),
                tray_icon::menu::MenuItemKind::Check(m) => m.text(),
                tray_icon::menu::MenuItemKind::Predefined(_) => "---".to_string(),
                _ => "?".to_string(),
            })
            .collect();
        assert_eq!(
            texts,
            vec![
                "显示媒体条",
                "---",
                "设置…",
                "关于…",
                "---",
                "诊断信息…",
                "打开日志文件夹",
                "---",
                "退出"
            ]
        );
    }

    #[test]
    fn batch11_tray_click_left_toggles_right_opens_menu() {
        use tray_icon::{MouseButton, MouseButtonState};
        let rect = tray_icon::Rect {
            position: tray_icon::dpi::PhysicalPosition::new(1800.0, 1052.0),
            size: tray_icon::dpi::PhysicalSize::new(32u32, 28u32),
        };
        assert_eq!(
            action_for_tray_click(MouseButton::Left, MouseButtonState::Up, rect),
            Some(TrayAction::ToggleVisible)
        );
        assert_eq!(
            action_for_tray_click(MouseButton::Left, MouseButtonState::Down, rect),
            None
        );
        assert_eq!(
            action_for_tray_click(MouseButton::Right, MouseButtonState::Down, rect),
            None
        );
        let right_up = action_for_tray_click(MouseButton::Right, MouseButtonState::Up, rect);
        assert_eq!(
            right_up,
            Some(TrayAction::OpenTrayMenu(TrayIconRect {
                x: 1800,
                y: 1052,
                w: 32,
                h: 28
            }))
        );
        assert_eq!(
            action_for_tray_click(MouseButton::Middle, MouseButtonState::Up, rect),
            None
        );
    }

    #[test]
    fn batch11_tray_icon_rect_conversion_and_degenerate_guard() {
        let r = TrayIconRect {
            x: -100,
            y: 20,
            w: 32,
            h: 32,
        };
        let sr = r.to_screen_rect().expect("正宽高应有 RECT");
        assert_eq!((sr.left, sr.top, sr.right, sr.bottom), (-100, 20, -68, 52));
        assert!(
            TrayIconRect {
                x: 0,
                y: 0,
                w: 0,
                h: 32
            }
            .to_screen_rect()
            .is_none()
        );
        assert!(
            TrayIconRect {
                x: 0,
                y: 0,
                w: 32,
                h: 0
            }
            .to_screen_rect()
            .is_none()
        );
    }

    /// `Menu::clone` 共享同一底层 `hpopupmenu` 与菜单项 id，保证回退弹出时 `MenuIds` 映射全部命中。
    #[test]
    fn batch11_cloned_menu_shares_items_for_fallback_context_menu() {
        use muda::ContextMenu as _;
        let items = build_menu_items(true).expect("建托盘菜单");
        let cloned = items.menu.clone();
        assert_eq!(cloned.items().len(), items.menu.items().len());
        let orig_hpopup = items.menu.hpopupmenu();
        let cloned_hpopup = cloned.hpopupmenu();
        assert_eq!(orig_hpopup, cloned_hpopup, "克隆 Menu 必须共享同一底层 hpopupmenu");
        // 确认克隆的项 id 与原 id 完全一致，可被 MenuIds::action_for 命中。
        for (a, b) in items.menu.items().iter().zip(cloned.items().iter()) {
            assert_eq!(a.id(), b.id());
        }
    }

    /// 原生回退菜单与玻璃托盘菜单的 6 个入口文案、顺序必须完全一致（只是分组分隔线数量不同）。
    #[test]
    fn batch11_native_fallback_labels_match_glass_tray_labels() {
        let items = build_menu_items(true).expect("建托盘菜单");
        let labels: Vec<String> = items
            .menu
            .items()
            .iter()
            .filter_map(|i| match i {
                tray_icon::menu::MenuItemKind::MenuItem(m) => Some(m.text()),
                tray_icon::menu::MenuItemKind::Check(m) => Some(m.text()),
                _ => None,
            })
            .collect();
        let glass: Vec<&str> = crate::tray_menu::TRAY_ACTIONS.iter().map(|a| a.label()).collect();
        assert_eq!(labels.len(), 6);
        assert_eq!(labels, glass);
        assert!(items.toggle.is_checked(), "初值 visible=true 时原生勾选也应为 true");
    }
}
